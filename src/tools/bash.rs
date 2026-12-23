//! bash: run a shell command in the workspace root and return its output. Asks the user first only when
//! risk.rs finds the command hard to undo.

use std::path::Path;
use std::pin::pin;
use std::time::Duration;

use anyhow::anyhow;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse_args;
use crate::llm::ToolSpec;
use crate::shell::{Exit, Shell};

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
             timeout. Output longer than \
             {MAX_OUTPUT_CHARS} characters keeps only the end. Times out after \
             {DEFAULT_TIMEOUT_SECS} seconds unless timeout_secs is set (at most \
             {MAX_TIMEOUT_SECS}): then the command and everything it started is stopped, and you get \
             its output so far."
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
    let limit = args
        .timeout_secs
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .min(MAX_TIMEOUT_SECS);
    let (shell, pipe) = Shell::spawn(&args.command, Path::new(super::WORKSPACE_DIR))?;
    // If this call is cancelled (the future is dropped), so is the last handle on the shell, which stops it
    let mut run = pin!(shell.run(pipe));
    match tokio::time::timeout(Duration::from_secs(limit), &mut run).await {
        Ok(exit) => Ok(finished(exit, &shell.output().text(MAX_OUTPUT_CHARS))),
        Err(_) => {
            shell.stop();
            run.await;
            Err(timed_out(limit, &shell.output().text(MAX_OUTPUT_CHARS)))
        }
    }
}

fn finished(exit: Exit, output: &str) -> String {
    match exit {
        Exit::Code(0) => output.to_string(),
        Exit::Code(code) => format!("{output}\n[exit code {code}]"),
        Exit::Signal => format!("{output}\n[killed by a signal]"),
    }
}

fn timed_out(limit: u64, output: &str) -> anyhow::Error {
    let problem = format!("command timed out after {limit}s and was stopped");
    if output.trim().is_empty() {
        anyhow!("{problem}. It printed nothing")
    } else {
        anyhow!("{problem}. Its output so far:\n{output}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::tests::{eventually, is_running, long_sleep};

    #[tokio::test]
    async fn runs_commands() {
        let out = run(&json!({"command": "echo hi; echo oops >&2"}))
            .await
            .unwrap();
        assert_eq!(out, "hi\noops\n");
        let out = run(&json!({"command": "exit 3"})).await.unwrap();
        assert_eq!(out, "\n[exit code 3]");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_timeout_stops_everything_and_keeps_the_output() {
        let sleep = long_sleep();
        let command = format!("echo so far; {sleep} | cat; echo never");
        let err = run(&json!({"command": command, "timeout_secs": 1}))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "command timed out after 1s and was stopped. Its output so far:\nso far\n"
        );
        eventually("all of it is gone", || !is_running(&sleep));
        let err = run(&json!({"command": "sleep 5", "timeout_secs": 1})).await;
        assert!(err.unwrap_err().to_string().ends_with("printed nothing"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_call_stops_everything() {
        let sleep = long_sleep();
        let arguments = json!({"command": format!("{sleep}; echo ok")});
        let call = tokio::spawn(async move { run(&arguments).await });
        eventually("it runs", || is_running(&sleep));
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        eventually("all of it is gone", || !is_running(&sleep));
    }
}
