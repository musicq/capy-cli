//! bash: run a shell command in the workspace root and return its output. Asks the user first only when
//! risk.rs finds the command hard to undo.

use std::time::Duration;

use anyhow::{anyhow, bail};
use serde::Deserialize;
use serde_json::json;

use super::{Ended, Host, parse_args};
use crate::llm::{ToolCall, ToolResult, ToolSpec};
use crate::sandbox::{Plan, notes};
use crate::shell::{Exit, Script};
use crate::tasks::{ASKED, MAX_RUNNING, Waited};

const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 600;
/// Keep at most this many characters of output. Longer output keeps only the end: errors are usually last
const MAX_OUTPUT_CHARS: usize = 30_000;

/// How the results of background commands begin. The number comes next
const STARTED: &str = "Started as background task ";
const MOVED: &str = "Moved to background as task ";
const TIMED_OUT: &str = "command timed out after ";
const STOPPED: &str = "the command was stopped: ";

/// `background`: the model is there when a background task finishes (not in `capy -p`)
pub fn spec(background: bool) -> ToolSpec {
    let mut description = format!(
        "Run a command with `bash -c` in the workspace root and return its stdout, stderr \
         and exit code (as [exit code N] when non-zero). Each call is a new shell: cd and \
         variables don't carry over. stdin is closed, so interactive programs fail. Commands \
         that don't exit (servers, watchers, also when started with &) block until the \
         timeout. Output longer than \
         {MAX_OUTPUT_CHARS} characters keeps only the end. Times out after \
         {DEFAULT_TIMEOUT_SECS} seconds unless timeout_secs is set (at most \
         {MAX_TIMEOUT_SECS}): then the command and everything it started is stopped, and you get \
         its output so far."
    );
    let mut properties = json!({
        "command": {"type": "string", "description": "The command to run"},
        "timeout_secs": {"type": "integer", "description": "Timeout in seconds"},
    });
    if background {
        description.push_str(&format!(
            " With background: true the call returns a task number at once and the command goes on by \
             itself, without a time limit unless timeout_secs is set. Use it for servers and watchers, and for \
             anything likely to take over a minute (builds, long test suites, downloads, media conversion). \
             You get a message when it finishes: go on with other work or end your reply, and don't sleep, \
             poll or start it again. Don't add & to the command. At most {MAX_RUNNING} can run at a time."
        ));
        properties["background"] =
            json!({"type": "boolean", "description": "Don't wait for the command"});
    }
    ToolSpec {
        name: "bash".to_string(),
        description,
        parameters: json!({
            "type": "object",
            "properties": properties,
            "required": ["command"],
        }),
    }
}

#[derive(Deserialize)]
struct Args {
    command: String,
    timeout_secs: Option<u64>,
    #[serde(default)]
    background: bool,
}

pub async fn run(call: &ToolCall, host: &Host, plan: &Plan) -> anyhow::Result<String> {
    let args: Args = parse_args(&call.arguments)?;
    if let Some(program) = super::by_sandbox(call, plan) {
        bail!(notes::not_run(&program));
    }
    let script = Script {
        text: args.command.clone(),
        plan: plan.clone(),
    };
    if args.background {
        if !host.kit.background() {
            bail!("background commands aren't available in this run; run it without background");
        }
        let limit = args.timeout_secs.map(Duration::from_secs);
        let id = host.tasks.start(&call.id, script, limit)?;
        return Ok(format!(
            "{STARTED}{id}. You get a message when it finishes; don't wait or poll for it. The task tool \
             shows its output or stops it."
        ));
    }
    let limit = args
        .timeout_secs
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .min(MAX_TIMEOUT_SECS);
    let waited = host.tasks.run(
        &call.id,
        script,
        Duration::from_secs(limit),
        host.kit.background(),
        MAX_OUTPUT_CHARS,
    );
    match waited.await? {
        Waited::Finished {
            exit,
            output,
            notes,
        } => {
            // capy's own words come after the program's
            let add = |text: String| {
                notes
                    .iter()
                    .fold(text, |text, note| notes::added(text, note))
            };
            match finished(exit, &output) {
                Ok(result) => Ok(add(result)),
                Err(e) => Err(anyhow!(add(e.to_string()))),
            }
        }
        Waited::TimedOut { output, notes } => {
            let text = timed_out(limit, &output).to_string();
            let add = |text, note: &String| notes::added(text, note);
            Err(anyhow!(notes.iter().fold(text, add)))
        }
        Waited::Moved { id, output } => {
            let output = match output.is_empty() {
                true => "It has printed nothing so far".to_string(),
                false => format!("The end of its output so far:\n{output}"),
            };
            Ok(format!(
                "{MOVED}{id}, because the user said something while it ran. It wasn't stopped or restarted: \
                 don't run it again. It has no time limit now, and you get a message when it finishes. {output}"
            ))
        }
    }
}

/// The result of a call that was cancelled just after its command had become a background task
pub fn in_background(id: u64) -> String {
    format!(
        "{STARTED}{id}. The user stopped your reply, but not this command: it still runs, and you get a \
         message when it finishes."
    )
}

/// The task's number, if the result says that the command runs in the background
pub fn task_number(result: &str) -> Option<&str> {
    let rest = result
        .strip_prefix(STARTED)
        .or(result.strip_prefix(MOVED))?;
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    (end > 0).then_some(&rest[..end])
}

/// Whether the result says that the command was moved there
pub fn was_moved(result: &str) -> bool {
    result.starts_with(MOVED)
}

/// How the command of this result ended
pub fn ended(result: &ToolResult) -> Ended {
    if let Some(id) = task_number(&result.content).and_then(|id| id.parse().ok()) {
        return Ended::Task(id);
    }
    if result.is_error {
        let is_stopped = [TIMED_OUT, STOPPED]
            .iter()
            .any(|start| result.content.starts_with(start));
        return if is_stopped {
            Ended::Badly
        } else {
            Ended::NotRun
        };
    }
    if notes::hides_failure(&result.content) {
        return Ended::Hidden;
    }
    let mut lines = result.content.lines().rev();
    let last = lines.find(|line| !notes::is_note(line)).unwrap_or_default();
    let code = last
        .strip_prefix("[exit code ")
        .and_then(|code| code.strip_suffix(']'));
    match code.and_then(|code| code.parse().ok()) {
        Some(code) => Ended::Code(code),
        None if last == "[killed by a signal]" => Ended::Badly,
        None => Ended::Code(0),
    }
}

fn finished(exit: Exit, output: &str) -> anyhow::Result<String> {
    Ok(match exit {
        Exit::Code(0) => output.to_string(),
        Exit::Code(code) => format!("{output}\n[exit code {code}]"),
        Exit::Signal => format!("{output}\n[killed by a signal]"),
        Exit::Terminal => {
            let printed = match output.trim().is_empty() {
                true => String::new(),
                false => format!(". Its output:\n{output}"),
            };
            bail!(
                "{STOPPED}{ASKED}. Use an option or a command that doesn't ask, or tell the \
                 user what to run themselves{printed}"
            )
        }
    })
}

fn timed_out(limit: u64, output: &str) -> anyhow::Error {
    let problem = format!("{TIMED_OUT}{limit}s and was stopped");
    if output.trim().is_empty() {
        anyhow!("{problem}. It printed nothing")
    } else {
        anyhow!("{problem}. Its output so far:\n{output}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::tests::{eventually, is_asleep, is_running, long_sleep};
    use serde_json::Value;

    async fn run(arguments: &Value) -> anyhow::Result<String> {
        let call = ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: arguments.clone(),
        };
        super::run(&call, &Host::test(".").0, &Plan::none()).await
    }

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
        eventually("it runs", || is_asleep(&sleep));
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        eventually("all of it is gone", || !is_running(&sleep));
    }

    #[tokio::test]
    async fn a_result_says_how_its_command_ended() {
        for (command, expected) in [
            ("echo hi", Ended::Code(0)),
            ("echo hi; exit 3", Ended::Code(3)),
            ("kill -9 $$", Ended::Badly),
            ("(exit 3) | cat", Ended::Hidden),
            ("sleep 60", Ended::Badly),
        ] {
            let answer = run(&serde_json::json!({"command": command, "timeout_secs": 1})).await;
            let result = ToolResult {
                call_id: String::new(),
                is_error: answer.is_err(),
                content: answer.unwrap_or_else(|e| e.to_string()),
                images: Vec::new(),
            };
            assert_eq!(ended(&result), expected, "{command}");
        }
        let result = |content: String, is_error| ToolResult {
            call_id: String::new(),
            content,
            is_error,
            images: Vec::new(),
        };
        assert_eq!(ended(&result(in_background(7), false)), Ended::Task(7));
        assert_eq!(
            ended(&result("could not start bash".into(), true)),
            Ended::NotRun
        );
    }
}
