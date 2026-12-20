//! 统一的数据类型：按“对话里真正发生的事”建模，不照搬任何一家的 JSON。
//!
//! 现在只有第 1 步用得到的部分。工具调用（ToolCall / ToolResult / ToolSpec）在第 2 步加，
//! 流式增量事件和用量统计在用到它们的那一步加

/// 对话历史里的一条
#[derive(Debug, Clone)]
pub enum Message {
    User(Vec<UserContent>),
    Assistant(AssistantMessage),
}

#[derive(Debug, Clone)]
pub enum UserContent {
    Text(String),
    // 以后：Image { mime, data }
}

/// 模型的一条回复
#[derive(Debug, Clone)]
pub struct AssistantMessage {
    /// 一次回复可以同时有思考、文字（以后还有工具调用），顺序有意义
    pub content: Vec<AssistantContent>,
    pub stop: StopReason,
}

#[derive(Debug, Clone)]
pub enum AssistantContent {
    Text(String),
    /// 思考过程。DeepSeek 带 tools 请求时要求原样传回，所以必须存进历史
    Thinking(String),
}

impl AssistantMessage {
    /// 回复里所有文字拼起来（不含思考），给界面显示用
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                AssistantContent::Text(text) => Some(text.as_str()),
                AssistantContent::Thinking(_) => None,
            })
            .collect()
    }
}

/// 模型为什么停下来
#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    /// 说完了
    EndTurn,
    /// 要调用工具（第 2 步开始用）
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
}
