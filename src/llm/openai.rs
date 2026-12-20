//! OpenAI Chat Completions 协议的适配器。DeepSeek 用的就是它。
//!
//! 只做两件事：把统一类型转成请求 JSON，把响应 JSON 转回统一类型。
//! 现在是非流式：一次请求等完整回复回来，只发一个 Done 事件。第 3 步换成 SSE 流式，
//! 上层不用改

use std::sync::LazyLock;

use anyhow::{Context as _, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::Provider;
use super::model::Model;
use super::stream::{EventStream, StreamEvent};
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
            let result = send(&http, model, &body).await.map(StreamEvent::Done);
            // 上层已经不要了（EventStream 被 drop）的话 send 会失败，忽略就好
            let _ = tx.send(result).await;
        });
        stream
    }
}

async fn send(
    http: &reqwest::Client,
    model: &Model,
    body: &Value,
) -> anyhow::Result<AssistantMessage> {
    let api_key = std::env::var(model.api_key_env)
        .with_context(|| format!("没有设置环境变量 {}", model.api_key_env))?;
    let response = http
        .post(format!("{}/chat/completions", model.base_url))
        .bearer_auth(api_key)
        .json(body)
        .send()
        .await
        .context("请求发不出去")?;

    // 出错时（key 不对、余额不足……）服务器会在响应体里说明原因，读出来一起报
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!("{} 返回 {status}: {body}", model.provider);
    }

    let response: Response = response.json().await.context("看不懂返回的 JSON")?;
    parse_response(model, response)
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
                messages.push(json!({"role": "user", "content": user_text(content)}));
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

    let mut body = json!({"model": model.id, "messages": messages});
    if !ctx.tools.is_empty() {
        body["tools"] = ctx.tools.iter().map(tool_json).collect();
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

fn user_text(content: &[UserContent]) -> String {
    content
        .iter()
        .map(|block| match block {
            UserContent::Text(text) => text.as_str(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn assistant_json(model: &Model, reply: &AssistantMessage) -> Value {
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool_calls = Vec::new();
    for block in &reply.content {
        match block {
            AssistantContent::Text(t) => text.push_str(t),
            AssistantContent::Thinking(t) => thinking.push_str(t),
            AssistantContent::ToolCall(call) => tool_calls.push(tool_call_json(call)),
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

// ---- 响应 JSON → 统一类型 ----

/// 只写我们关心的字段，其他字段 serde 会忽略
#[derive(Deserialize)]
struct Response {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: ResponseMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct ResponseMessage {
    /// 只调用工具、不说话的时候是 null
    content: Option<String>,
    tool_calls: Option<Vec<ResponseToolCall>>,
    /// 其他字段都收在这里。思考内容的字段名各家不一样（看 Compat），没法写死成 struct 字段
    #[serde(flatten)]
    rest: Map<String, Value>,
}

#[derive(Deserialize)]
struct ResponseToolCall {
    id: String,
    function: ResponseFunction,
}

#[derive(Deserialize)]
struct ResponseFunction {
    name: String,
    arguments: String,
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

fn parse_response(model: &Model, response: Response) -> anyhow::Result<AssistantMessage> {
    let choice = response
        .choices
        .into_iter()
        .next()
        .context("返回里没有 choices")?;
    let mut message = choice.message;

    let mut content = Vec::new();
    if let Some(field) = model.compat.reasoning_field
        && let Some(Value::String(thinking)) = message.rest.remove(field)
        && !thinking.is_empty()
    {
        content.push(AssistantContent::Thinking(thinking));
    }
    if let Some(text) = message.content
        && !text.is_empty()
    {
        content.push(AssistantContent::Text(text));
    }
    for call in message.tool_calls.unwrap_or_default() {
        content.push(AssistantContent::ToolCall(ToolCall {
            id: call.id,
            name: call.function.name,
            arguments: parse_arguments(call.function.arguments),
        }));
    }

    Ok(AssistantMessage {
        content,
        stop: stop_reason(choice.finish_reason.as_deref()),
    })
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
            })
        );
    }

    #[test]
    fn system_prompt_and_thinking_are_sent() {
        let reply = AssistantMessage {
            content: vec![
                AssistantContent::Thinking("想一想".to_string()),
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
    fn response_json() {
        // 文档里的响应格式，多出来的字段会被忽略
        let body = r#"{
            "id": "x", "object": "chat.completion", "created": 1, "model": "deepseek-flash",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "你好！", "reasoning_content": "想一想"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
        }"#;
        let reply = parse_response(deepseek(), serde_json::from_str(body).unwrap()).unwrap();
        assert_eq!(reply.text(), "你好！");
        assert_eq!(reply.stop, StopReason::EndTurn);
        assert!(matches!(
            &reply.content[0],
            AssistantContent::Thinking(t) if t == "想一想"
        ));
    }

    #[test]
    fn tool_round_trip() {
        // 模型要求调用工具
        let body = r#"{"choices": [{
            "message": {
                "content": null,
                "tool_calls": [
                    {"id": "call_1", "type": "function",
                     "function": {"name": "read_file", "arguments": "{\"path\": \"a.rs\"}"}},
                    {"id": "call_2", "type": "function",
                     "function": {"name": "read_file", "arguments": "{oops"}}
                ]
            },
            "finish_reason": "tool_calls"
        }]}"#;
        let reply = parse_response(deepseek(), serde_json::from_str(body).unwrap()).unwrap();
        assert_eq!(reply.stop, StopReason::ToolUse);
        let calls: Vec<_> = reply.tool_calls().collect();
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
        let body =
            r#"{"choices": [{"message": {"content": "写到一半"}, "finish_reason": "length"}]}"#;
        let reply = parse_response(deepseek(), serde_json::from_str(body).unwrap()).unwrap();
        assert_eq!(reply.stop, StopReason::MaxTokens);
        assert_eq!(reply.content.len(), 1);
    }
}
