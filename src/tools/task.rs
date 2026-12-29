//! task: read what a background task printed, or stop it. Background tasks come from bash (bash.rs) and agent (agent.rs)

use anyhow::{anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Host, parse_args};
use crate::llm::ToolSpec;
use crate::sandbox::notes;
use crate::tasks::{StoppedBy, TaskInfo, TaskState};

/// As much as bash returns
const MAX_OUTPUT_CHARS: usize = 30_000;

/// `commands`: whether they can go on in the background. Sub-agents always can
pub fn spec(commands: bool) -> ToolSpec {
    let (description, number) = match commands {
        true => (
            "Read the output of a background task (a command run with bash's background: true, or one that was moved to \
             the background), or stop the task and everything it started. You get a message when a task finishes, so \
             don't use this to wait for it. Agents are such tasks too: output gives an agent's whole work with its \
             report, stop ends it.",
            "The task's number",
        ),
        false => (
            "Read an agent's whole work with its report (output), or end the agent (stop). You get a message when an \
             agent finishes, so don't use this to wait for it.",
            "The agent's number",
        ),
    };

    ToolSpec {
        name: "task".to_string(),
        description: description.to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["output", "stop"]},
                "id": {"type": "integer", "description": number},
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
            bail!("{} isn't running: it {}", name(&before), before.outcome());
        }
        tasks.stop_and_wait(args.id, StoppedBy::Model).await;
    }
    let (info, output) = tasks
        .output(args.id, MAX_OUTPUT_CHARS)
        .ok_or_else(unknown)?;
    let output = &notes::unforged(output);
    let output = output.trim_end();
    let output = match args.lines {
        Some(lines) => {
            let all: Vec<&str> = output.lines().collect();
            all[all.len().saturating_sub(lines)..].join("\n")
        }
        None => output.to_string(),
    };
    let state = format!("{} {}.", name(&info), info.outcome());
    Ok(if info.agent.is_some() {
        format!("{state} Its work so far:\n{output}")
    } else if output.is_empty() {
        format!("{state} It has printed nothing")
    } else {
        format!("{state} Its output:\n{output}")
    })
}

fn name(task: &TaskInfo) -> String {
    match task.agent {
        Some(_) => format!("Agent {}", task.id),
        None => format!("Background task {}", task.id),
    }
}

pub fn describe(arguments: &Value) -> String {
    let action = arguments.get("action").and_then(Value::as_str);
    let id = arguments.get("id").map(Value::to_string);
    format!("task  {} {}", action.unwrap_or(""), id.unwrap_or_default())
}
