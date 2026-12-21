//! bash: run a shell command in the workspace root and return its output. Asks the user first only when
//! risk.rs finds the command hard to undo.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse_args;
use crate::llm::ToolSpec;

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 600;
/// Keep at most this many characters of output. Longer output keeps only the end: errors are usually last
const MAX_OUTPUT_CHARS: usize = 30_000;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "bash".to_string(),
        description: format!(
            "Run a command with `bash -c` in the workspace root and return its stdout, stderr \
             and exit code (as [exit code N] when non-zero). Each call is a new shell: cd and \
             variables don't carry over. stdin is closed, so interactive programs fail. Commands \
             that don't exit (servers, watchers, also when started with &) block until the \
             timeout, and a command that times out returns no output. Output longer than \
             {MAX_OUTPUT_CHARS} characters keeps only the end. Times out after \
             {DEFAULT_TIMEOUT_SECS} seconds unless timeout_secs is set (at most \
             {MAX_TIMEOUT_SECS})."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The command to run"},
                "timeout_secs": {"type": "integer", "description": "Timeout in seconds"},
            },
            "required": ["command"],
        }),
    }
}

#[derive(Deserialize)]
struct Args {
    command: String,
    timeout_secs: Option<u64>,
}

pub async fn run(arguments: &Value) -> anyhow::Result<String> {
    let args: Args = parse_args(arguments)?;
    let timeout = args
        .timeout_secs
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .min(MAX_TIMEOUT_SECS);

    let mut command = tokio::process::Command::new("bash");
    command
        .current_dir(super::WORKSPACE_DIR)
        .arg("-c")
        .arg(&args.command)
        .stdin(Stdio::null())
        // If this call is cancelled (the future is dropped), kill the process too instead of leaving it running
        .kill_on_drop(true);

    let output = match tokio::time::timeout(Duration::from_secs(timeout), command.output()).await {
        Ok(output) => output.context("could not start bash")?,
        Err(_) => bail!("command timed out after {timeout}s and was stopped"),
    };

    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&stderr);
    }
    let mut text = keep_tail(&text, MAX_OUTPUT_CHARS);
    match output.status.code() {
        Some(0) => {}
        Some(code) => text.push_str(&format!("\n[exit code {code}]")),
        None => text.push_str("\n[killed by a signal]"),
    }
    Ok(text)
}

/// Keep only the last max characters
fn keep_tail(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_string();
    }
    let tail: String = text.chars().skip(total - max).collect();
    format!("... ({} characters cut)\n{tail}", total - max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn runs_commands() {
        let out = run(&json!({"command": "echo hi; echo oops >&2"}))
            .await
            .unwrap();
        assert_eq!(out, "hi\noops\n");
        let out = run(&json!({"command": "exit 3"})).await.unwrap();
        assert_eq!(out, "\n[exit code 3]");
        let err = run(&json!({"command": "sleep 5", "timeout_secs": 1}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("after 1s"));
    }

    #[test]
    fn keeps_the_end() {
        assert_eq!(keep_tail("abcdef", 3), "... (3 characters cut)\ndef");
        assert_eq!(keep_tail("abc", 3), "abc");
    }
}
