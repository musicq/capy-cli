//! agent 能用的工具。
//!
//! 每个工具一个文件，各自提供 spec()（告诉模型它是干什么的、参数长什么样）和 run()。
//! 这里用一个 match 按名字分发，而不是 trait + dyn：工具一共就几个，
//! 一眼能看全；run 是 async fn，放进 dyn trait 也会碰到 async fn 不能 dyn 的问题

mod read_file;

use anyhow::{Context as _, bail};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::llm::{ToolCall, ToolResult, ToolSpec};

/// 发给模型的工具列表
pub fn specs() -> Vec<ToolSpec> {
    vec![read_file::spec()]
}

/// 执行一次工具调用。出错不往上抛，而是变成 is_error 的结果交给模型，让它自己调整
pub async fn run(call: &ToolCall) -> ToolResult {
    let result = match call.name.as_str() {
        "read_file" => read_file::run(&call.arguments).await,
        other => Err(anyhow::anyhow!("没有叫 {other} 的工具")),
    };
    match result {
        Ok(content) => ToolResult {
            call_id: call.id.clone(),
            content,
            is_error: false,
        },
        Err(e) => ToolResult {
            call_id: call.id.clone(),
            content: format!("Error: {e:#}"),
            is_error: true,
        },
    }
}

/// 给界面看的一行：调用了什么工具、对什么东西
pub fn describe(call: &ToolCall) -> String {
    let arg = |key: &str| {
        call.arguments
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    match call.name.as_str() {
        "read_file" => format!("read_file  {}", arg("path")),
        other => other.to_string(),
    }
}

/// 给界面看的结果摘要（完整结果只发给模型）
pub fn summarize(call: &ToolCall, result: &ToolResult) -> String {
    if result.is_error {
        let first = result.content.lines().next().unwrap_or("");
        return format!("✗ {first}");
    }
    match call.name.as_str() {
        "read_file" => format!("读了 {} 行", result.content.lines().count()),
        _ => String::new(),
    }
}

/// 把 JSON 参数转成工具自己的参数 struct。serde 会检查字段和类型，
/// 模型给错了就得到一条说明哪里不对的错误
fn parse_args<T: DeserializeOwned>(arguments: &Value) -> anyhow::Result<T> {
    if let Value::String(raw) = arguments {
        bail!("参数不是合法的 JSON：{raw}");
    }
    serde_json::from_value(arguments.clone()).context("参数格式不对")
}
