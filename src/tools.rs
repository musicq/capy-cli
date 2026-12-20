//! agent 能用的工具。
//!
//! 每个工具一个文件，各自提供 spec()（告诉模型它是干什么的、参数长什么样）和 run()，
//! 要用户确认的工具还有 preview()（确认前给用户看要做什么）。
//! 这里用一个 match 按名字分发，而不是 trait + dyn：工具一共就几个，
//! 一眼能看全；run 是 async fn，放进 dyn trait 也会碰到 async fn 不能 dyn 的问题

mod bash;
mod edit_file;
mod grep;
mod read_file;
mod write_file;

use anyhow::{Context as _, bail};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::llm::{ToolCall, ToolResult, ToolSpec};

/// 发给模型的工具列表
pub fn specs() -> Vec<ToolSpec> {
    vec![
        read_file::spec(),
        grep::spec(),
        edit_file::spec(),
        write_file::spec(),
        bash::spec(),
    ]
}

/// 确认预览里最多显示几行
const PREVIEW_LINES: usize = 8;

/// 会改文件、会执行命令的工具，执行前要用户点头
pub fn needs_approval(name: &str) -> bool {
    matches!(name, "write_file" | "edit_file" | "bash")
}

/// 请用户确认时给他看的内容
pub fn preview(call: &ToolCall) -> String {
    match call.name.as_str() {
        "write_file" => write_file::preview(&call.arguments),
        "edit_file" => edit_file::preview(&call.arguments),
        // 命令本身就是要确认的内容。describe 只显示第一行的前 80 个字，
        // 多行或者很长的命令这里完整显示
        "bash" => {
            let command = call.arguments.get("command").and_then(Value::as_str);
            match command {
                Some(command) if command.contains('\n') || command.chars().count() > 80 => {
                    command.to_string()
                }
                _ => String::new(),
            }
        }
        _ => String::new(),
    }
}

/// 执行一次工具调用。出错不往上抛，而是变成 is_error 的结果交给模型，让它自己调整
pub async fn run(call: &ToolCall) -> ToolResult {
    let result = match call.name.as_str() {
        "read_file" => read_file::run(&call.arguments).await,
        "grep" => grep::run(&call.arguments).await,
        "edit_file" => edit_file::run(&call.arguments).await,
        "write_file" => write_file::run(&call.arguments).await,
        "bash" => bash::run(&call.arguments).await,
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
        "read_file" | "edit_file" | "write_file" => format!("{}  {}", call.name, arg("path")),
        "grep" => {
            let path = call.arguments.get("path").and_then(Value::as_str);
            match path {
                Some(path) => format!("grep  {}  在 {path}", arg("pattern")),
                None => format!("grep  {}", arg("pattern")),
            }
        }
        // 多行命令只显示第一行，太长的截断
        "bash" => {
            let first = arg("command").lines().next().unwrap_or("");
            let short: String = first.chars().take(80).collect();
            let more = short.len() < arg("command").len();
            format!("bash  {short}{}", if more { " …" } else { "" })
        }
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
        // 文件内容的每一行都是“行号\t内容”，末尾的提示行不算
        "read_file" => {
            let lines = result.content.lines().filter(|line| line.contains('\t'));
            format!("读了 {} 行", lines.count())
        }
        "grep" if result.content == "No matches." => "没有找到".to_string(),
        "grep" => format!("{} 处匹配", result.content.lines().count()),
        "edit_file" => "已修改".to_string(),
        "write_file" => "已写入".to_string(),
        // 命令输出只说有几行，点开才看得到内容
        "bash" => match result.content.trim_end().lines().count() {
            0 => "（没有输出）".to_string(),
            n => format!("输出 {n} 行"),
        },
        _ => String::new(),
    }
}

/// 折叠起来、点开才显示的详细内容。
/// 改文件的显示改了什么（和确认时的预览一样），其他的显示工具的完整输出
pub fn detail(call: &ToolCall, result: &ToolResult) -> Option<String> {
    let detail = match call.name.as_str() {
        "edit_file" | "write_file" if !result.is_error => preview(call),
        _ => result.content.clone(),
    };
    (!detail.trim().is_empty()).then_some(detail)
}

/// 把 JSON 参数转成工具自己的参数 struct。serde 会检查字段和类型，
/// 模型给错了就得到一条说明哪里不对的错误
fn parse_args<T: DeserializeOwned>(arguments: &Value) -> anyhow::Result<T> {
    if let Value::String(raw) = arguments {
        bail!("参数不是合法的 JSON：{raw}");
    }
    serde_json::from_value(arguments.clone()).context("参数格式不对")
}
