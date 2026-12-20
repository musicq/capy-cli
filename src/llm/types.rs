//! 统一的数据类型：按“对话里真正发生的事”建模，不照搬任何一家的 JSON。
//!
//! 类型在第一次用到时才加：流式增量事件在第 3 步加，用量统计等到要显示时再加

use serde_json::Value;

use super::model::Api;

/// 对话历史里的一条
#[derive(Debug, Clone)]
pub enum Message {
    User(Vec<UserContent>),
    Assistant(AssistantMessage),
    /// 工具执行的结果。它既不是 user 也不是 assistant：OpenAI 把它放成 role "tool"，
    /// Anthropic 把它塞进 user 消息里。统一层不偏向任何一家，由适配器各自转换
    ToolResult(ToolResult),
}

#[derive(Debug, Clone)]
pub enum UserContent {
    Text(String),
    /// 一张图片。mime 是 image/png 或 image/jpeg，data 是 base64 编码的图片
    Image {
        mime: String,
        data: String,
    },
}

/// 模型的一条回复
#[derive(Debug, Clone)]
pub struct AssistantMessage {
    /// 一次回复可以同时有思考、文字和多个工具调用，顺序有意义
    pub content: Vec<AssistantContent>,
    pub stop: StopReason,
}

#[derive(Debug, Clone)]
pub enum AssistantContent {
    Text(String),
    /// 思考过程。DeepSeek 带 tools 请求时要求原样传回；Anthropic 的思考带签名，
    /// 也要原样传回。所以必须存进历史
    Thinking {
        text: String,
        /// Anthropic 用它验证思考内容没被改过。DeepSeek 没有，是 None
        signature: Option<String>,
    },
    ToolCall(ToolCall),
    /// 某个协议特有、统一层不理解的块（比如 Anthropic 换模型接手时的 fallback 块）。
    /// 原样存着，只有同一个协议的适配器会把它送回去，其他协议直接跳过
    Opaque {
        api: Api,
        block: Value,
    },
}

/// 模型要求调用一个工具
#[derive(Debug, Clone)]
pub struct ToolCall {
    /// 模型生成的 id，工具结果要带着它回去，模型才知道哪个结果对应哪次调用
    pub id: String,
    pub name: String,
    /// 解析好的 JSON 参数。OpenAI 返回的是 JSON 字符串，Anthropic 返回的是对象，
    /// 统一存成对象；字符串不是合法 JSON 时原样存成 Value::String，交给工具报错
    pub arguments: Value,
}

#[derive(Debug, Clone)]
pub struct ToolResult {
    pub call_id: String,
    pub content: String,
    pub is_error: bool,
}

/// 告诉模型有哪些工具可以用
#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: String,
    /// 模型靠这段描述决定什么时候用它、怎么用它，要写清楚
    pub description: String,
    /// 参数的 JSON Schema
    pub parameters: Value,
}

impl AssistantMessage {
    /// 回复里所有文字拼起来（不含思考），给界面显示用
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                AssistantContent::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// 回复里的所有工具调用
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.content.iter().filter_map(|block| match block {
            AssistantContent::ToolCall(call) => Some(call),
            _ => None,
        })
    }
}

/// 模型为什么停下来
#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    /// 说完了
    EndTurn,
    /// 要调用工具
    ToolUse,
    /// 输出超长被截断
    MaxTokens,
    /// 被安全策略拒绝
    Refusal,
    /// 其他原因，保留原始值方便排查
    Other(String),
}

/// 发给模型的全部上下文。用 owned 类型，方便整个 move 进后台任务
#[derive(Debug, Clone, Default)]
pub struct Context {
    /// 系统提示，空字符串就不发
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
}
