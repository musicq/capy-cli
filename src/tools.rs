//! The tools the agent can use.
//!
//! One file per tool, each providing spec() (tells the model what it does and what its arguments look like) and run();
//! tools that need approval also have preview() (shows the user what will happen before approving).
//! Dispatch here is a match on the name rather than trait + dyn: there are only a few tools,
//! so you can see them all at a glance; and run is an async fn, which would hit the "async fn can't be dyn" problem in a dyn trait

mod bash;
mod edit_file;
mod grep;
mod read_file;
mod write_file;

use anyhow::{Context as _, bail};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::llm::{ToolCall, ToolResult, ToolSpec};

/// The tool list sent to the model
pub fn specs() -> Vec<ToolSpec> {
    vec![
        read_file::spec(),
        grep::spec(),
        edit_file::spec(),
        write_file::spec(),
        bash::spec(),
    ]
}

/// Show at most this many lines in the approval preview
const PREVIEW_LINES: usize = 8;

/// Tools that change files or run commands need the user's go-ahead first
pub fn needs_approval(name: &str) -> bool {
    matches!(name, "write_file" | "edit_file" | "bash")
}

/// What to show the user when asking for approval
pub fn preview(call: &ToolCall) -> String {
    match call.name.as_str() {
        "write_file" => write_file::preview(&call.arguments),
        "edit_file" => edit_file::preview(&call.arguments),
        // The command itself is what's being approved. describe only shows the first 80 characters of the first line,
        // so multi-line or long commands are shown in full here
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

/// Run one tool call. Errors aren't returned upwards; they become an is_error result for the model, so it can adjust
pub async fn run(call: &ToolCall) -> ToolResult {
    let result = match call.name.as_str() {
        "read_file" => read_file::run(&call.arguments).await,
        "grep" => grep::run(&call.arguments).await,
        "edit_file" => edit_file::run(&call.arguments).await,
        "write_file" => write_file::run(&call.arguments).await,
        "bash" => bash::run(&call.arguments).await,
        other => Err(anyhow::anyhow!("no tool named {other}")),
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

/// One line for the UI: which tool was called, on what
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
                Some(path) => format!("grep  {}  in {path}", arg("pattern")),
                None => format!("grep  {}", arg("pattern")),
            }
        }
        // Multi-line commands show only the first line, long ones are cut
        "bash" => {
            let first = arg("command").lines().next().unwrap_or("");
            let short: String = first.chars().take(80).collect();
            let more = short.len() < arg("command").len();
            format!("bash  {short}{}", if more { " …" } else { "" })
        }
        other => other.to_string(),
    }
}

/// Result summary for the UI (the full result only goes to the model)
pub fn summarize(call: &ToolCall, result: &ToolResult) -> String {
    if result.is_error {
        let first = result.content.lines().next().unwrap_or("");
        return format!("✗ {first}");
    }
    match call.name.as_str() {
        // Every line of file content is "line number\tcontent"; the trailing note line doesn't count
        "read_file" => {
            let lines = result.content.lines().filter(|line| line.contains('\t'));
            format!("read {} lines", lines.count())
        }
        "grep" if result.content == "No matches." => "no matches".to_string(),
        "grep" => format!("{} matches", result.content.lines().count()),
        "edit_file" => "edited".to_string(),
        "write_file" => "written".to_string(),
        // Command output only says how many lines; expand to see the content
        "bash" => match result.content.trim_end().lines().count() {
            0 => "(no output)".to_string(),
            n => format!("{n} lines of output"),
        },
        _ => String::new(),
    }
}

/// Detailed content that is folded away and shown when expanded.
/// File edits show what changed (the same as the approval preview), everything else shows the tool's full output
pub fn detail(call: &ToolCall, result: &ToolResult) -> Option<String> {
    let detail = match call.name.as_str() {
        "edit_file" | "write_file" if !result.is_error => preview(call),
        _ => result.content.clone(),
    };
    (!detail.trim().is_empty()).then_some(detail)
}

/// Turn the JSON arguments into the tool's own argument struct. serde checks the fields and types,
/// so if the model got them wrong it gets an error saying what's wrong
fn parse_args<T: DeserializeOwned>(arguments: &Value) -> anyhow::Result<T> {
    if let Value::String(raw) = arguments {
        bail!("arguments are not valid JSON: {raw}");
    }
    serde_json::from_value(arguments.clone()).context("wrong argument format")
}
