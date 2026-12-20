//! 调用 DeepSeek 的聊天接口。
//!
//! DeepSeek 用的是 OpenAI 兼容格式：POST https://api.deepseek.com/chat/completions，
//! 请求体里带上模型名和整段对话历史，返回模型的下一条回复。
//! 模型本身不记得之前说过什么，“多轮对话”就是每次都把完整历史重新发一遍。
//!
//! 这是最简单的版本：一次请求，等完整回复回来（不是流式的）

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

const URL: &str = "https://api.deepseek.com/chat/completions";
const MODEL: &str = "deepseek-flash";

/// 对话里的一条消息。role 是 "system" / "user" / "assistant"
#[derive(Clone, Serialize)]
pub struct ChatMessage {
    pub role: &'static str,
    pub content: String,
}

impl ChatMessage {
    pub fn user(content: impl Into<String>) -> Self {
        ChatMessage {
            role: "user",
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        ChatMessage {
            role: "assistant",
            content: content.into(),
        }
    }
}

/// 请求体。Serialize 会把它转成 JSON：{"model": "...", "messages": [...]}
#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
}

/// 响应体里我们只关心 choices[0].message.content，其他字段不写就会被忽略
#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: ResponseMessage,
}

#[derive(Deserialize)]
struct ResponseMessage {
    /// 可能是 null（比如只调用工具、不说话的时候），所以是 Option
    content: Option<String>,
}

pub struct Client {
    /// reqwest::Client 内部有连接池，建一个反复用，不要每次请求都新建
    http: reqwest::Client,
    api_key: String,
}

impl Client {
    /// 从环境变量 DEEPSEEK_API_KEY 读 key
    pub fn from_env() -> anyhow::Result<Self> {
        let api_key =
            std::env::var("DEEPSEEK_API_KEY").context("没有设置环境变量 DEEPSEEK_API_KEY")?;
        Ok(Client {
            http: reqwest::Client::new(),
            api_key,
        })
    }

    /// 把整段对话发过去，返回模型的回复
    pub async fn chat(&self, messages: &[ChatMessage]) -> anyhow::Result<String> {
        let response = self
            .http
            .post(URL)
            .bearer_auth(&self.api_key)
            .json(&ChatRequest {
                model: MODEL,
                messages,
            })
            .send()
            .await
            .context("请求发不出去")?;

        // 出错时（key 不对、余额不足……）服务器会在响应体里说明原因，读出来一起报
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!("DeepSeek 返回 {status}: {body}");
        }

        let body: ChatResponse = response.json().await.context("看不懂返回的 JSON")?;
        let content = body
            .choices
            .into_iter()
            .next()
            .and_then(|choice| choice.message.content)
            .unwrap_or_default();
        Ok(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_json() {
        let messages = [ChatMessage::user("你好")];
        let json = serde_json::to_value(ChatRequest {
            model: MODEL,
            messages: &messages,
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "model": "deepseek-flash",
                "messages": [{"role": "user", "content": "你好"}],
            })
        );
    }

    #[test]
    fn response_json() {
        // 文档里的响应格式，多出来的字段会被忽略
        let body = r#"{
            "id": "x", "object": "chat.completion", "created": 1, "model": "deepseek-flash",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "你好！", "reasoning_content": "..."},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
        }"#;
        let response: ChatResponse = serde_json::from_str(body).unwrap();
        assert_eq!(
            response.choices[0].message.content.as_deref(),
            Some("你好！")
        );
    }
}
