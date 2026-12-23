//! task: read what a background task printed, or stop it. Background tasks come from bash (bash.rs)

use anyhow::{anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Host, parse_args};
use crate::llm::ToolSpec;
use crate::tasks::{StoppedBy, TaskState};

/// As much as bash returns
const MAX_OUTPUT_CHARS: usize = 30_000;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "task".to_string(),
        description: "Read the output of a background task (a command run with bash's background: true, or \
                      one that was moved to the background), or stop the task and everything it started. You \
                      get a message when a task finishes, so don't use this to wait for it."
            .to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["output", "stop"]},
                "id": {"type": "integer", "description": "The task's number"},
                "lines": {"type": "integer", "description": "With output: only the last lines (default: all that fits)"},
            },
            "required": ["action", "id"],
        }),
    }
}

#[derive(Deserialize)]
struct Args {
    action: Action,
    id: u64,
    lines: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Output,
    Stop,
}

pub async fn run(arguments: &Value, host: &Host) -> anyhow::Result<String> {
    let args: Args = parse_args(arguments)?;
    let tasks = &host.tasks;
    let unknown = || anyhow!("there is no background task {}", args.id);
    if matches!(args.action, Action::Stop) {
        let before = tasks.get(args.id).ok_or_else(unknown)?;
        if before.state != TaskState::Running {
            bail!(
                "background task {} isn't running: it {}",
                args.id,
                before.outcome()
            );
        }
        tasks.stop_and_wait(args.id, StoppedBy::Model).await;
    }
    let (info, output) = tasks
        .output(args.id, MAX_OUTPUT_CHARS)
        .ok_or_else(unknown)?;
    let output = output.trim_end();
    let output = match args.lines {
        Some(lines) => {
            let all: Vec<&str> = output.lines().collect();
            all[all.len().saturating_sub(lines)..].join("\n")
        }
        None => output.to_string(),
    };
    let state = format!("Background task {} {}.", info.id, info.outcome());
    Ok(if output.is_empty() {
        format!("{state} It has printed nothing")
    } else {
        format!("{state} Its output:\n{output}")
    })
}

pub fn describe(arguments: &Value) -> String {
    let action = arguments.get("action").and_then(Value::as_str);
    let id = arguments.get("id").map(Value::to_string);
    format!("task  {} {}", action.unwrap_or(""), id.unwrap_or_default())
}
