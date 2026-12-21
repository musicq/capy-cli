//! `capy -p`: run one task to completion without the TUI, for scripts and other agents.
//!
//! It drives the same agent loop as the TUI (agent::run_turn, same system prompt, tools and adapters) and only
//! replaces the front end: instead of drawing AgentEvents, [`Run`] turns them into stdout/stderr output in one of
//! three formats, and answers approval questions itself, since there's nobody to ask.
//!
//! Approvals: a call that would ask in the TUI is denied unless `--allow-risky`. In the TUI a denial ends the
//! turn so the user can say what to do instead; here nobody will, so the run carries on: the denied call's result
//! is reworded to tell the model it can't be approved in this run, and the model gets another request to adapt.
//! Every approval (tools::risk today, anything later that sends AgentEvent::Approve) goes through the same path.
//!
//! Run is a plain state machine over AgentEvents writing to any `Write`, so tests feed it scripted events;
//! [`run`] wires it to the real agent, stdout/stderr and Ctrl+C

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;

use crate::agent::{self, AgentEvent};
use crate::cli::OutputFormat;
use crate::llm::{Message, Model, StopReason, StreamEvent, ToolCall, Usage, UserContent};
use crate::prompt::SessionPrompt;
use crate::tools;
use crate::ui::usage_meter::{Cost, WEB_REQUEST_USD, model_cost};

/// After this many denied actions the model is clearly stuck on something it can't do here; stop paying for it
const MAX_DENIALS: u32 = 8;

/// How the process ends. 130 is the shell convention for "killed by SIGINT" (128 + 2)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Success,
    /// Model, API or runtime failure, including hitting --max-turns
    Failed,
    /// Bad flags, unknown model or effort, empty prompt
    Usage,
    Interrupted,
}

impl Exit {
    pub fn code(self) -> u8 {
        match self {
            Exit::Success => 0,
            Exit::Failed => 1,
            Exit::Usage => 2,
            Exit::Interrupted => 130,
        }
    }
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        ExitCode::from(exit.code())
    }
}

/// Everything about a run that's decided before it starts
pub struct Options {
    pub model: &'static Model,
    pub effort: Option<&'static str>,
    pub format: OutputFormat,
    pub allow_risky: bool,
    pub max_turns: Option<u32>,
    pub verbose: bool,
}

/// What the driver should do after an event
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Keep reading this turn's events
    More,
    /// The turn ended because of a denial: start another one with the history so far
    Again,
    /// The turn ended (successfully or with an error): print the result
    Finished,
    /// Stop the running turn now (--max-turns), then print the result
    Stop,
}

/// The state of one headless run: the conversation so far, counters for the result, and where output goes
pub struct Run<'a, O: Write, E: Write> {
    options: &'a Options,
    out: O,
    err: E,
    started: Instant,
    /// The conversation, rebuilt from events the way the TUI does, so a run can continue after a denial
    history: Vec<Message>,
    /// The text of the last reply: the result
    result: String,
    /// Model requests made
    turns: u32,
    tool_calls: u32,
    /// Billed DeepSeek web searches and fetches, priced on top of the model's tokens
    web_requests: u64,
    usage: Usage,
    error: Option<String>,
    /// Calls seen in replies, by id, to name and summarise their results
    calls: HashMap<String, ToolCall>,
    /// Calls we denied, by id, with the reason they needed approval
    denied: HashMap<String, &'static str>,
    /// A call was denied in the turn running now
    denied_this_turn: bool,
    denials: u32,
}

impl<'a, O: Write, E: Write> Run<'a, O, E> {
    pub fn new(options: &'a Options, prompt: String, out: O, err: E) -> Self {
        Self {
            options,
            out,
            err,
            started: Instant::now(),
            history: vec![Message::User(vec![UserContent::Text(prompt)])],
            result: String::new(),
            turns: 0,
            tool_calls: 0,
            web_requests: 0,
            usage: Usage::default(),
            error: None,
            calls: HashMap::new(),
            denied: HashMap::new(),
            denied_this_turn: false,
            denials: 0,
        }
    }

    /// The history to send for the next turn
    pub fn history(&self) -> Vec<Message> {
        self.history.clone()
    }

    /// The first stream-json event: what this run is using
    pub fn start(&mut self, cwd: &std::path::Path) {
        self.stream(&Event::Start {
            model: self.options.model.name(),
            effort: self.options.effort,
            cwd: cwd.display().to_string(),
            allow_risky: self.options.allow_risky,
        });
    }

    pub fn on_event(&mut self, event: AgentEvent) -> Step {
        match event {
            AgentEvent::RequestStart => {
                if let Some(max) = self.options.max_turns
                    && self.turns >= max
                {
                    self.error = Some(format!("stopped: reached --max-turns {max}"));
                    return Step::Stop;
                }
                self.turns += 1;
                self.stream(&Event::Request { turn: self.turns });
            }
            AgentEvent::Stream(StreamEvent::Usage(usage)) => self.usage.add(usage),
            // A billed DeepSeek search or fetch: part of the run's cost
            AgentEvent::WebRequest => self.web_requests += 1,
            // Text deltas, thinking and tool-call starts are for live display; the complete reply follows
            AgentEvent::Stream(_) => {}
            AgentEvent::Reply(reply) => {
                let text = reply.text();
                let calls: Vec<ToolCall> = reply.tool_calls().cloned().collect();
                let stop = stop_name(&reply.stop);
                if !text.is_empty() {
                    self.stream(&Event::Assistant { text: &text, stop });
                }
                if self.verbose() {
                    // The final reply goes to stdout; text alongside tool calls is progress
                    if !calls.is_empty() && !text.trim().is_empty() {
                        let _ = writeln!(self.err, "{}", text.trim());
                    }
                    if let Some(notice) = stop_notice(&reply.stop) {
                        let _ = writeln!(self.err, "capy: {notice}");
                    }
                }
                for call in &calls {
                    self.tool_calls += 1;
                    self.stream(&Event::ToolCall {
                        id: &call.id,
                        name: &call.name,
                        arguments: &call.arguments,
                    });
                    if self.verbose() {
                        let _ = writeln!(self.err, "→ {}", one_line(&tools::describe(call)));
                    }
                    self.calls.insert(call.id.clone(), call.clone());
                }
                self.result = text;
                self.history.push(Message::Assistant(reply));
            }
            AgentEvent::Approve {
                call,
                reason,
                reply,
            } => {
                let allow = self.options.allow_risky;
                // If the agent has already gone (cancelled), nobody needs the answer
                let _ = reply.send(allow);
                self.stream(&Event::Approval {
                    id: &call.id,
                    name: &call.name,
                    reason,
                    decision: if allow { "allowed" } else { "denied" },
                });
                if allow {
                    if self.verbose() {
                        let _ = writeln!(self.err, "capy: allowed {}: {reason}", call.name);
                    }
                } else {
                    let _ = writeln!(
                        self.err,
                        "capy: denied {}: {reason} (use --allow-risky)",
                        call.name
                    );
                    self.denied.insert(call.id, reason);
                    self.denied_this_turn = true;
                    self.denials += 1;
                }
            }
            AgentEvent::ToolResult(mut result) => {
                if let Some(reason) = self.denied.get(&result.call_id) {
                    result.content = denial_message(reason);
                }
                let call = self.calls.get(&result.call_id);
                let summary = call.map(|call| one_line(&tools::summarize(call, &result)));
                let name = call.map(|call| call.name.clone());
                let event = Event::ToolResult {
                    id: &result.call_id,
                    name: name.as_deref(),
                    is_error: result.is_error,
                    summary: summary.as_deref(),
                };
                self.stream(&event);
                if self.verbose()
                    && let Some(summary) = summary.filter(|s| !s.is_empty())
                {
                    let _ = writeln!(self.err, "  {summary}");
                }
                self.history.push(Message::ToolResult(result));
            }
            AgentEvent::Error(error) => self.error = Some(error),
            AgentEvent::Done => {
                if self.error.is_some() || !std::mem::take(&mut self.denied_this_turn) {
                    return Step::Finished;
                }
                if self.denials >= MAX_DENIALS {
                    self.error = Some(format!(
                        "stopped after {} denied actions (use --allow-risky to run them)",
                        self.denials
                    ));
                    return Step::Finished;
                }
                return Step::Again;
            }
        }
        Step::More
    }

    /// Print the result and say how the process should exit
    pub fn finish(mut self) -> Exit {
        let exit = if self.error.is_some() {
            Exit::Failed
        } else {
            Exit::Success
        };
        self.report(exit)
    }

    /// Ctrl+C: the turn was cancelled
    pub fn interrupted(mut self) -> Exit {
        self.error = Some("interrupted".into());
        self.report(Exit::Interrupted)
    }

    fn report(&mut self, exit: Exit) -> Exit {
        if let Some(error) = &self.error {
            let _ = writeln!(self.err, "capy: {error}");
        }
        match self.options.format {
            OutputFormat::Text if self.error.is_none() => {
                let text = self.result.trim_end();
                let _ = writeln!(self.out, "{text}");
            }
            OutputFormat::Text => {}
            OutputFormat::Json | OutputFormat::StreamJson => {
                let result = self.result_event();
                let _ = writeln!(self.out, "{}", to_line(&result));
            }
        }
        let _ = self.out.flush();
        exit
    }

    /// The final object, for both json and stream-json
    fn result_event(&self) -> Event<'_> {
        let usage = self.usage;
        // Only a fully priced run gets a cost: a partial sum would look like the whole bill.
        // Rounded to a millionth of a cent so float noise doesn't show
        let cost_usd = match model_cost(usage, self.options.model.price) {
            Cost::Exact(usd) => {
                let usd = usd + self.web_requests as f64 * WEB_REQUEST_USD;
                Some((usd * 1e8).round() / 1e8)
            }
            _ => None,
        };
        Event::Result {
            result: &self.result,
            model: self.options.model.name(),
            effort: self.options.effort,
            turns: self.turns,
            tool_calls: self.tool_calls,
            usage: UsageCounts {
                input: usage.input,
                output: usage.output,
                cache_read: usage.cache_read,
                cache_write: usage.cache_write,
            },
            cost_usd,
            duration_ms: self.started.elapsed().as_millis() as u64,
            is_error: self.error.is_some(),
            error: self.error.as_deref(),
        }
    }

    fn stream(&mut self, event: &Event) {
        if self.options.format == OutputFormat::StreamJson {
            let _ = writeln!(self.out, "{}", to_line(event));
            let _ = self.out.flush();
        }
    }

    fn verbose(&self) -> bool {
        self.options.verbose && self.options.format == OutputFormat::Text
    }
}

/// The stream-json events, one JSON object per line (documented in HEADLESS.md). A derived Serialize keeps the
/// fields in this order, with `type` first, which json! (a sorted map) wouldn't
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event<'a> {
    Start {
        model: String,
        effort: Option<&'a str>,
        cwd: String,
        allow_risky: bool,
    },
    Request {
        turn: u32,
    },
    Assistant {
        text: &'a str,
        stop: &'a str,
    },
    ToolCall {
        id: &'a str,
        name: &'a str,
        arguments: &'a Value,
    },
    Approval {
        id: &'a str,
        name: &'a str,
        reason: &'a str,
        decision: &'a str,
    },
    ToolResult {
        id: &'a str,
        name: Option<&'a str>,
        is_error: bool,
        summary: Option<&'a str>,
    },
    Result {
        result: &'a str,
        model: String,
        effort: Option<&'a str>,
        turns: u32,
        tool_calls: u32,
        usage: UsageCounts,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
        duration_ms: u64,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<&'a str>,
    },
}

#[derive(Serialize)]
struct UsageCounts {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
}

/// Serializing these plain structs can't fail
fn to_line(event: &Event) -> String {
    serde_json::to_string(event).expect("events serialize")
}

/// What the model is told instead of the TUI's "The user denied this action": nobody can approve anything in
/// this run, so asking again won't help, but another way of doing it might
fn denial_message(reason: &str) -> String {
    format!(
        "Denied: capy is running non-interactively (capy -p) and this action needs approval ({reason}). \
         Nobody can approve it in this run. Do the task another way if you can; otherwise finish and \
         tell the user which command or change they need to run themselves."
    )
}

fn stop_name(stop: &StopReason) -> &str {
    match stop {
        StopReason::EndTurn => "end_turn",
        StopReason::ToolUse => "tool_use",
        StopReason::MaxTokens => "max_tokens",
        StopReason::Refusal => "refusal",
        StopReason::Other(reason) => reason,
    }
}

fn stop_notice(stop: &StopReason) -> Option<&'static str> {
    match stop {
        StopReason::MaxTokens => Some("the reply hit the output limit and was cut off"),
        StopReason::Refusal => Some("the model refused to answer"),
        _ => None,
    }
}

/// Tool descriptions and summaries can span lines (a multi-line command); progress stays one line per row
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What the driver loop waits on: the agent's events, or Ctrl+C
enum Input {
    Agent(AgentEvent),
    Interrupt,
}

/// Run one task with the real agent, stdout, stderr and Ctrl+C
pub fn run(options: Options, prompt: String, warning: Option<&str>) -> Exit {
    if let Some(warning) = warning {
        eprintln!("capy: warning: {}", warning.trim_start_matches('⚠').trim());
    }
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("capy: couldn't start the async runtime: {e}");
            return Exit::Failed;
        }
    };
    // MCP servers, like the TUI's. A one-shot run can't use a server that connects later, so wait until each has
    // connected or failed (bounded by its startup_timeout_sec) before the first request
    let mcp = crate::mcp::start(runtime.handle());
    if let Some(warning) = &mcp.warning {
        eprintln!("capy: warning: {}", warning.trim_start_matches('⚠').trim());
    }
    while crate::mcp::connecting() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    for notice in mcp.notices.try_iter() {
        if let crate::mcp::Notice::Failed { server, reason } = notice {
            eprintln!("capy: warning: MCP server {server} failed: {reason}");
        }
    }
    let exit = drive(&runtime, options, prompt);
    // Stop stdio servers before exiting, as the TUI does
    runtime.block_on(crate::mcp::shutdown());
    exit
}

/// The run itself, once the runtime and MCP servers are up
fn drive(runtime: &tokio::runtime::Runtime, options: Options, prompt: String) -> Exit {
    let mut session = match SessionPrompt::capture() {
        Ok(session) => session,
        Err(e) => {
            eprintln!("capy: can't read the working directory: {e}");
            return Exit::Failed;
        }
    };
    // The same skills the TUI offers, so a headless run can use them too
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let external = crate::skills::external_skills_enabled(
        crate::llm::REGISTRY.external_skills(),
        std::env::var_os("CAPY_DISABLE_EXTERNAL_SKILLS").as_deref(),
    );
    let skills = crate::skills::SkillCatalog::discover(
        session.workspace_root(),
        session.git_root(),
        home.as_deref(),
        external,
    );
    if let Some(warning) = skills.warning() {
        eprintln!("capy: warning: {warning}");
    }
    session.set_skills_section(skills.render_prompt_section());
    let system = session.render(options.model);
    let root: PathBuf = session.workspace_root().to_path_buf();

    // One channel for everything the loop waits on. The agent sends to its own channel (one per turn), and a
    // small thread forwards into this one, so Ctrl+C can wake the same blocking recv without polling
    let (tx, rx) = mpsc::channel();
    let interrupt = tx.clone();
    runtime.spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = interrupt.send(Input::Interrupt);
        }
    });

    let mut run = Run::new(&options, prompt, io::stdout(), io::stderr());
    run.start(session.workspace_root());
    loop {
        let (events_tx, events) = mpsc::channel();
        let handle = runtime.spawn(agent::run_turn(
            options.model,
            options.effort,
            system.clone(),
            run.history(),
            root.clone(),
            events_tx,
        ));
        let forward = tx.clone();
        std::thread::spawn(move || {
            for event in events {
                if forward.send(Input::Agent(event)).is_err() {
                    break;
                }
            }
        });
        let step = loop {
            match rx.recv() {
                Ok(Input::Agent(event)) => match run.on_event(event) {
                    Step::More => {}
                    step => break Some(step),
                },
                // The loop holds a sender itself, so recv only fails if that's gone; treat it like Ctrl+C
                Ok(Input::Interrupt) | Err(_) => break None,
            }
        };
        match step {
            Some(Step::Again) => continue,
            Some(Step::Finished) => return run.finish(),
            Some(Step::Stop) | None => {
                // Like Esc in the TUI: the task stops at its next await and drops what it holds, killing a
                // running bash command (kill_on_drop). Wait for that before exiting
                handle.abort();
                let _ = runtime.block_on(handle);
                return match step {
                    None => run.interrupted(),
                    _ => run.finish(),
                };
            }
            Some(Step::More) => unreachable!("handled in the loop"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{AssistantContent, AssistantMessage, ToolResult};
    use serde_json::json;
    use tokio::sync::oneshot;

    fn options(format: OutputFormat) -> Options {
        Options {
            model: crate::llm::find("deepseek/deepseek-flash").unwrap(),
            effort: Some("high"),
            format,
            allow_risky: false,
            max_turns: None,
            verbose: false,
        }
    }

    fn call(id: &str, command: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: "bash".into(),
            arguments: json!({ "command": command }),
        }
    }

    fn reply(text: &str, calls: Vec<ToolCall>) -> AgentEvent {
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(AssistantContent::Text(text.into()));
        }
        let stop = if calls.is_empty() {
            StopReason::EndTurn
        } else {
            StopReason::ToolUse
        };
        content.extend(calls.into_iter().map(AssistantContent::ToolCall));
        AgentEvent::Reply(AssistantMessage { content, stop })
    }

    fn result(id: &str, content: &str, is_error: bool) -> AgentEvent {
        AgentEvent::ToolResult(ToolResult {
            call_id: id.into(),
            content: content.into(),
            is_error,
            images: Vec::new(),
        })
    }

    fn usage(input: u64, output: u64) -> AgentEvent {
        AgentEvent::Stream(StreamEvent::Usage(Usage {
            input,
            output,
            cache_read: 0,
            cache_write: 0,
        }))
    }

    /// A turn that lists files, then answers
    fn listing_turn() -> Vec<AgentEvent> {
        vec![
            AgentEvent::RequestStart,
            AgentEvent::Stream(StreamEvent::ThinkingDelta("hmm".into())),
            AgentEvent::Stream(StreamEvent::TextDelta("Let me look".into())),
            usage(1000, 10),
            reply("Let me look.", vec![call("c1", "ls src")]),
            result("c1", "main.rs\nui.rs\n", false),
            AgentEvent::RequestStart,
            usage(2000, 20),
            reply("main.rs and ui.rs", vec![]),
            AgentEvent::Done,
        ]
    }

    struct Output {
        exit: Exit,
        out: String,
        err: String,
        steps: Vec<Step>,
    }

    /// Feed events to a Run until it says the turn is over, then finish it
    fn drive(options: &Options, events: Vec<AgentEvent>) -> Output {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut run = Run::new(options, "task".into(), &mut out, &mut err);
        let mut steps = Vec::new();
        for event in events {
            let step = run.on_event(event);
            if step != Step::More {
                steps.push(step);
            }
        }
        let exit = run.finish();
        Output {
            exit,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
            steps,
        }
    }

    fn lines(text: &str) -> Vec<Value> {
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn exit_codes() {
        assert_eq!(Exit::Success.code(), 0);
        assert_eq!(Exit::Failed.code(), 1);
        assert_eq!(Exit::Usage.code(), 2);
        assert_eq!(Exit::Interrupted.code(), 130);
    }

    #[test]
    fn text_prints_only_the_final_answer() {
        let output = drive(&options(OutputFormat::Text), listing_turn());
        assert_eq!(output.exit, Exit::Success);
        assert_eq!(output.steps, [Step::Finished]);
        assert_eq!(output.out, "main.rs and ui.rs\n");
        assert_eq!(output.err, "");
    }

    #[test]
    fn verbose_text_reports_progress_on_stderr() {
        let options = Options {
            verbose: true,
            ..options(OutputFormat::Text)
        };
        let output = drive(&options, listing_turn());
        assert_eq!(output.out, "main.rs and ui.rs\n");
        assert_eq!(output.err, "Let me look.\n→ bash ls src\n  2 lines\n");
    }

    #[test]
    fn json_prints_one_result_object() {
        let output = drive(&options(OutputFormat::Json), listing_turn());
        let objects = lines(&output.out);
        assert_eq!(objects.len(), 1);
        let result = &objects[0];
        assert_eq!(result["type"], "result");
        assert_eq!(result["result"], "main.rs and ui.rs");
        assert_eq!(result["model"], "deepseek/deepseek-flash");
        assert_eq!(result["effort"], "high");
        assert_eq!(result["turns"], 2);
        assert_eq!(result["tool_calls"], 1);
        assert_eq!(
            result["usage"],
            json!({"input": 3000, "output": 30, "cache_read": 0, "cache_write": 0})
        );
        // 3000 input at $0.30/M + 30 output at $1.20/M
        let cost = result["cost_usd"].as_f64().unwrap();
        assert!((cost - 0.000936).abs() < 1e-9, "{cost}");
        assert!(result["duration_ms"].is_u64());
        assert_eq!(result["is_error"], false);
        assert!(result.get("error").is_none());
    }

    #[test]
    fn stream_json_reports_each_step_then_the_result() {
        let output = drive(&options(OutputFormat::StreamJson), listing_turn());
        let events = lines(&output.out);
        let types: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(
            types,
            [
                "request",
                "assistant",
                "tool_call",
                "tool_result",
                "request",
                "assistant",
                "result"
            ]
        );
        assert_eq!(events[0], json!({"type": "request", "turn": 1}));
        assert_eq!(
            events[1],
            json!({"type": "assistant", "text": "Let me look.", "stop": "tool_use"})
        );
        assert_eq!(
            events[2],
            json!({"type": "tool_call", "id": "c1", "name": "bash", "arguments": {"command": "ls src"}})
        );
        assert_eq!(
            events[3],
            json!({"type": "tool_result", "id": "c1", "name": "bash", "is_error": false, "summary": "2 lines"})
        );
        assert_eq!(events[6]["result"], "main.rs and ui.rs");
        assert_eq!(events[6]["turns"], 2);
    }

    #[test]
    fn start_event_names_the_setup() {
        let options = options(OutputFormat::StreamJson);
        let mut out = Vec::new();
        let mut run = Run::new(&options, "task".into(), &mut out, Vec::new());
        run.start(std::path::Path::new("/work"));
        drop(run);
        assert_eq!(
            lines(&String::from_utf8(out).unwrap()),
            [json!({
                "type": "start",
                "model": "deepseek/deepseek-flash",
                "effort": "high",
                "cwd": "/work",
                "allow_risky": false,
            })]
        );
    }

    /// The agent's side of one risky call: it asks, gets an answer, and (on a denial) reports the TUI's result
    fn risky_turn(answer: oneshot::Sender<bool>) -> Vec<AgentEvent> {
        vec![
            AgentEvent::RequestStart,
            reply("", vec![call("r1", "git push"), call("r2", "echo after")]),
            AgentEvent::Approve {
                call: call("r1", "git push"),
                reason: "pushes to a remote",
                reply: answer,
            },
        ]
    }

    #[test]
    fn risky_calls_are_denied_and_the_run_carries_on() {
        let options = options(OutputFormat::StreamJson);
        let (answer, decision) = oneshot::channel();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut run = Run::new(&options, "task".into(), &mut out, &mut err);
        for event in risky_turn(answer) {
            assert_eq!(run.on_event(event), Step::More);
        }
        assert_eq!(decision.blocking_recv(), Ok(false));
        // What run_calls sends after a denial
        run.on_event(result("r1", "The user denied this action", true));
        run.on_event(result(
            "r2",
            "Not run: the user denied an earlier action",
            true,
        ));
        // The turn ended on a denial, so the model gets another request with the results
        assert_eq!(run.on_event(AgentEvent::Done), Step::Again);
        let history = run.history();
        assert_eq!(history.len(), 4);
        let Message::ToolResult(denied) = &history[2] else {
            panic!("expected the denied call's result");
        };
        assert!(denied.is_error);
        assert!(
            denied
                .content
                .starts_with("Denied: capy is running non-interactively")
        );
        assert!(denied.content.contains("(pushes to a remote)"));
        let Message::ToolResult(skipped) = &history[3] else {
            panic!("expected the skipped call's result");
        };
        assert_eq!(
            skipped.content,
            "Not run: the user denied an earlier action"
        );

        // The second turn answers without trying again
        for event in [
            AgentEvent::RequestStart,
            reply("I can't push here.", vec![]),
        ] {
            run.on_event(event);
        }
        assert_eq!(run.on_event(AgentEvent::Done), Step::Finished);
        assert_eq!(run.finish(), Exit::Success);

        let err = String::from_utf8(err).unwrap();
        assert_eq!(
            err,
            "capy: denied bash: pushes to a remote (use --allow-risky)\n"
        );
        let events = lines(&String::from_utf8(out).unwrap());
        let approval = events.iter().find(|e| e["type"] == "approval").unwrap();
        assert_eq!(
            approval,
            &json!({
                "type": "approval",
                "id": "r1",
                "name": "bash",
                "reason": "pushes to a remote",
                "decision": "denied",
            })
        );
        let result = events.last().unwrap();
        assert_eq!(result["result"], "I can't push here.");
        assert_eq!(result["turns"], 2);
        assert_eq!(result["tool_calls"], 2);
    }

    #[test]
    fn allow_risky_approves_and_says_nothing_by_default() {
        let options = Options {
            allow_risky: true,
            ..options(OutputFormat::Text)
        };
        let (answer, decision) = oneshot::channel();
        let mut events = risky_turn(answer);
        events.extend([
            result("r1", "pushed", false),
            result("r2", "after", false),
            AgentEvent::RequestStart,
            reply("Pushed.", vec![]),
            AgentEvent::Done,
        ]);
        let output = drive(&options, events);
        assert_eq!(decision.blocking_recv(), Ok(true));
        assert_eq!(output.steps, [Step::Finished]);
        assert_eq!(output.out, "Pushed.\n");
        assert_eq!(output.err, "");
    }

    #[test]
    fn a_model_that_keeps_trying_is_stopped() {
        let options = options(OutputFormat::Text);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut run = Run::new(&options, "task".into(), &mut out, &mut err);
        for round in 1..=MAX_DENIALS {
            let (answer, _decision) = oneshot::channel();
            for event in risky_turn(answer) {
                run.on_event(event);
            }
            run.on_event(result("r1", "The user denied this action", true));
            let step = run.on_event(AgentEvent::Done);
            let expected = if round < MAX_DENIALS {
                Step::Again
            } else {
                Step::Finished
            };
            assert_eq!(step, expected, "round {round}");
        }
        assert_eq!(run.finish(), Exit::Failed);
        assert!(out.is_empty());
        let err = String::from_utf8(err).unwrap();
        assert!(
            err.ends_with("capy: stopped after 8 denied actions (use --allow-risky to run them)\n")
        );
    }

    #[test]
    fn errors_go_to_stderr_and_fail() {
        let events = vec![
            AgentEvent::RequestStart,
            AgentEvent::Error("deepseek returned 401: bad key".into()),
            AgentEvent::Done,
        ];
        let output = drive(&options(OutputFormat::Text), events);
        assert_eq!(output.exit, Exit::Failed);
        assert_eq!(output.out, "");
        assert_eq!(output.err, "capy: deepseek returned 401: bad key\n");

        let events = vec![
            AgentEvent::RequestStart,
            AgentEvent::Error("no API key for deepseek".into()),
            AgentEvent::Done,
        ];
        let output = drive(&options(OutputFormat::Json), events);
        assert_eq!(output.exit, Exit::Failed);
        let result = &lines(&output.out)[0];
        assert_eq!(result["is_error"], true);
        assert_eq!(result["error"], "no API key for deepseek");
        assert_eq!(result["turns"], 1);
        // No tokens is a known cost of zero
        assert_eq!(result["cost_usd"], 0.0);
    }

    #[test]
    fn max_turns_stops_before_the_next_request() {
        let options = Options {
            max_turns: Some(1),
            ..options(OutputFormat::Json)
        };
        let output = drive(&options, listing_turn());
        assert_eq!(output.exit, Exit::Failed);
        // Stopped at the second RequestStart; the driver aborts the turn there
        assert_eq!(output.steps[0], Step::Stop);
        let result = &lines(&output.out)[0];
        assert_eq!(result["turns"], 1);
        assert_eq!(result["is_error"], true);
        assert_eq!(result["error"], "stopped: reached --max-turns 1");
        assert!(output.err.contains("reached --max-turns 1"));

        // Enough turns: no error
        let options = Options {
            max_turns: Some(2),
            ..options
        };
        assert_eq!(drive(&options, listing_turn()).exit, Exit::Success);
    }

    #[test]
    fn interrupt_reports_and_exits_130() {
        let options = options(OutputFormat::Json);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut run = Run::new(&options, "task".into(), &mut out, &mut err);
        run.on_event(AgentEvent::RequestStart);
        assert_eq!(run.interrupted(), Exit::Interrupted);
        assert_eq!(String::from_utf8(err).unwrap(), "capy: interrupted\n");
        let result = &lines(&String::from_utf8(out).unwrap())[0];
        assert_eq!(result["error"], "interrupted");
        assert_eq!(result["is_error"], true);
    }

    #[test]
    fn unpriced_usage_has_no_cost() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config = "[[models]]\nprovider = 'custom'\nid = 'm'\napi = 'openai'\n\
                      base_url = 'https://example.org'\napi_key_env = 'CUSTOM_KEY'\n";
        std::fs::write(&path, config).unwrap();
        let registry = Box::leak(Box::new(crate::llm::Registry::load(Some(&path))));
        assert!(registry.warning.is_none(), "{:?}", registry.warning);
        let options = Options {
            model: registry.find("custom/m").unwrap(),
            ..options(OutputFormat::Json)
        };
        let events = vec![
            AgentEvent::RequestStart,
            usage(10, 1),
            reply("ok", vec![]),
            AgentEvent::Done,
        ];
        let result = &lines(&drive(&options, events).out)[0];
        assert!(result.get("cost_usd").is_none());
        assert_eq!(result["model"], "custom/m");
    }
}
