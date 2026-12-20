//! 把 agent 发来的事件变成消息区里的显示。
//!
//! 一次模型请求在屏幕上是这样长出来的：
//! “思考中…”占位 → 思考内容（暗色，一边收一边显示，想完折叠成一行）→ 回复文字（一边收一边显示）
//! → 每个工具调用一条（结果回来后补在下面）

use std::collections::HashMap;
use std::time::Instant;

use super::messages::{MessageList, Role};
use crate::llm::{AssistantMessage, StopReason, StreamEvent, ToolCall, ToolResult};
use crate::tools;

#[derive(Default)]
pub struct TurnView {
    /// 最后一条消息是“思考中…”占位，真正的内容来了要先去掉它
    placeholder: bool,
    /// 正在流式显示的思考：(消息位置, 收到的内容, 开始时间)
    thinking: Option<(usize, String, Instant)>,
    /// 正在流式显示的回复文字：(消息位置, 收到的文字)
    text: Option<(usize, String)>,
    /// 这次请求里已经开始写的工具调用，按顺序存消息位置
    started_tools: Vec<usize>,
    /// 还没出结果的工具调用：调用 id → (消息位置, 调用本身)
    running_tools: HashMap<String, (usize, ToolCall)>,
}

impl TurnView {
    /// 开始一次模型请求
    pub fn request_start(&mut self, messages: &mut MessageList) {
        self.thinking = None;
        self.text = None;
        self.started_tools.clear();
        messages.push(Role::Assistant, "思考中…（Esc 取消）".to_string());
        self.placeholder = true;
    }

    pub fn stream(&mut self, messages: &mut MessageList, event: StreamEvent) {
        match event {
            StreamEvent::ThinkingDelta(delta) => match &mut self.thinking {
                Some((index, thinking, _)) => {
                    thinking.push_str(&delta);
                    messages.set_text(*index, thinking.clone());
                }
                None => {
                    self.remove_placeholder(messages);
                    let index = messages.push(Role::Thinking, delta.clone());
                    self.thinking = Some((index, delta, Instant::now()));
                }
            },
            StreamEvent::TextDelta(delta) => {
                self.end_thinking(messages);
                match &mut self.text {
                    Some((index, text)) => {
                        text.push_str(&delta);
                        messages.set_text(*index, text.clone());
                    }
                    None => {
                        self.remove_placeholder(messages);
                        let index = messages.push(Role::Assistant, delta.clone());
                        self.text = Some((index, delta));
                    }
                }
            }
            StreamEvent::ToolCallStart { name } => {
                self.end_thinking(messages);
                self.remove_placeholder(messages);
                let index = messages.push(Role::Tool, format!("{name} …"));
                self.started_tools.push(index);
            }
            // Done 不会转到界面来：agent 收到它就发 Reply
            StreamEvent::Done(_) => {}
        }
    }

    /// 一次请求的完整回复到了：补上截断之类的提示，工具调用换成完整的描述
    pub fn reply(&mut self, messages: &mut MessageList, reply: &AssistantMessage) {
        self.end_thinking(messages);
        self.remove_placeholder(messages);

        let mut text = reply.text();
        if let Some(notice) = stop_notice(&reply.stop) {
            text.push_str(&format!("\n\n⚠ {notice}"));
        }
        match self.text.take() {
            Some((index, _)) => messages.set_text(index, text),
            None if !text.is_empty() => {
                messages.push(Role::Assistant, text);
            }
            None => {}
        }

        // 流式时已经显示了“工具名 …”的，换成完整描述；没有的新加一条
        let started = std::mem::take(&mut self.started_tools);
        for (i, call) in reply.tool_calls().enumerate() {
            let description = tools::describe(call);
            let index = match started.get(i) {
                Some(&index) => {
                    messages.set_text(index, description);
                    index
                }
                None => messages.push(Role::Tool, description),
            };
            self.running_tools
                .insert(call.id.clone(), (index, call.clone()));
        }
        // 流里开了头、最后却不在回复里的工具调用（Claude 被拒绝后换模型接手时会丢掉前面的）
        for &index in started.iter().skip(reply.tool_calls().count()) {
            messages.set_text(index, "✗ 已放弃".to_string());
        }
    }

    /// 请用户确认一个工具调用：要做什么写在那次调用下面
    pub fn ask_approval(&mut self, messages: &mut MessageList, call: &ToolCall) {
        if let Some((index, _)) = self.running_tools.get(&call.id) {
            let mut text = tools::describe(call);
            let preview = tools::preview(call);
            if !preview.is_empty() {
                text.push('\n');
                text.push_str(&preview);
            }
            text.push_str("\n允许吗？ y 允许 · n 拒绝");
            messages.set_text(*index, text);
        }
    }

    /// 用户回答了确认：去掉提问，结果回来前先显示一个状态
    pub fn answered(&mut self, messages: &mut MessageList, call_id: &str, allowed: bool) {
        if let Some((index, call)) = self.running_tools.get(call_id) {
            let state = if allowed { "执行中…" } else { "已拒绝" };
            messages.set_text(*index, format!("{}\n{state}", tools::describe(call)));
        }
    }

    /// 用户按 Esc 取消了这一回合。返回还没出结果的工具调用 id：
    /// 历史里要给它们补上结果，不然下次请求 API 会报错
    pub fn cancel(&mut self, messages: &mut MessageList) -> Vec<String> {
        self.end_thinking(messages);
        self.remove_placeholder(messages);
        let mut unfinished = Vec::new();
        for (id, (index, call)) in self.running_tools.drain() {
            messages.set_text(index, format!("{}\n✗ 已取消", tools::describe(&call)));
            unfinished.push(id);
        }
        // 还在写的工具调用（参数没收完）也标上
        for &index in &self.started_tools {
            messages.set_text(index, "✗ 已取消".to_string());
        }
        messages.push(Role::Assistant, "⚠ 已取消".to_string());
        *self = TurnView::default();
        unfinished
    }

    /// 工具结果回来了，补在那次调用下面
    pub fn tool_result(&mut self, messages: &mut MessageList, result: &ToolResult) {
        if let Some((index, call)) = self.running_tools.remove(&result.call_id) {
            let summary = tools::summarize(&call, result);
            messages.set_text(index, format!("{}\n{summary}", tools::describe(&call)));
        }
    }

    pub fn error(&mut self, messages: &mut MessageList, error: &str) {
        self.end_thinking(messages);
        self.remove_placeholder(messages);
        messages.push(Role::Assistant, format!("⚠ 请求失败：{error}"));
    }

    /// 回合结束
    pub fn done(&mut self) {
        *self = TurnView::default();
    }

    fn remove_placeholder(&mut self, messages: &mut MessageList) {
        if self.placeholder {
            messages.pop();
            self.placeholder = false;
        }
    }

    /// 思考结束了（开始说话或调用工具）：整段思考折叠成一行
    fn end_thinking(&mut self, messages: &mut MessageList) {
        if let Some((index, _, start)) = self.thinking.take() {
            let seconds = start.elapsed().as_secs_f32();
            messages.set_text(index, format!("思考了 {seconds:.1} 秒"));
        }
    }
}

/// 不是正常说完的话，在回复后面提示一下原因
fn stop_notice(stop: &StopReason) -> Option<String> {
    match stop {
        StopReason::EndTurn | StopReason::ToolUse => None,
        StopReason::MaxTokens => Some("回复太长，被截断了".to_string()),
        StopReason::Refusal => Some("模型拒绝回答".to_string()),
        StopReason::Other(reason) => Some(format!("回复异常结束：{reason}")),
    }
}
