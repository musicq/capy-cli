//! `capy -p`: run one task to completion without the TUI, for scripts and other agents.
//!
//! It drives the same engine as the TUI (session::Session: same agent loop, system prompt, tools and adapters)
//! and only replaces the front end: instead of drawing the session's events, [`Run`] turns them into
//! stdout/stderr output in one of three formats.
//!
//! Approvals: nobody can answer them here, so the session runs with a policy instead of asking. A call that would
//! ask in the TUI is denied unless `--allow-risky` (`deny-continue`): the denied call's result tells the model it
//! can't be approved in this run, the model gets another request to adapt, and after 8 denials the turn fails.
//! `--max-turns` is the session's `max_requests`.
//!
//! Sub-agents: the turn, and so the run, lasts until all of them have ended (session/agents.rs). What they use counts in
//! the result; what they do isn't printed, only that they started and how they ended.
//!
//! Run is a plain state machine over session events writing to any `Write`, so tests feed it a session driven by
//! scripted agent events; [`run`] wires it to a real session, stdout/stderr and the signals (signals.rs)
//!
//! Threads: a run is a thread like a TUI conversation, journalled the same way. `-c` and `--resume ID` continue
//! one (the host opens it and passes it in [`Thread`]); its earlier events are not printed again. The result
//! object names the thread (`thread_id`) when it is saved.
//!
//! The session runs in this process ([`run`]), which serves the thread's socket meanwhile (daemon/host.rs), or in the
//! process that already has the thread, or with `--detach` in a new background process ([`run_remote`]). In those two
//! cases the model is set and the policies sent with the message, because that process may be one a TUI started.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::cli::OutputFormat;
use crate::client::{self, Client, Down, Update};
use crate::compact::Trigger;
use crate::daemon::host;
use crate::daemon::spawn::{self, Outdated};
use crate::llm::{Model, Price, RetryInfo, Usage, in_words};
use crate::prompt::SessionPrompt;
use crate::proto::Hello;
use crate::sandbox::{Group, Info, Opening, State, Until, tilde};
use crate::session::Refused;
use crate::session::{
    self, ApprovalPolicy, Command, KeyStatus, Level, Outcome, Response, Resume, Show, TurnSend,
};
use crate::signals;
use crate::subagent::AgentInfo;
use crate::tasks::{TaskInfo, TaskState};
use crate::thread::journal::Changes;
use crate::thread::{ThreadId, ThreadStore};
use crate::ui::usage_meter::{Cost, ModelUsage, format_short, total_cost};

/// How long the process that has the thread may take to cancel the turn. The result has to be out before whoever sent
/// the signal loses patience
const CANCELLING: Duration = Duration::from_secs(3);

/// How the process ends
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Success,
    /// Model, API or runtime failure, including hitting --max-turns
    Failed,
    /// Bad flags, unknown model or effort, empty prompt
    Usage,
    /// A signal, with the code for it: 128 + its number, as shells do it
    Interrupted(u8),
}

impl Exit {
    pub fn code(self) -> u8 {
        match self {
            Exit::Success => 0,
            Exit::Failed => 1,
            Exit::Usage => 2,
            Exit::Interrupted(code) => code,
        }
    }
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        ExitCode::from(exit.code())
    }
}

/// Where the run's thread lives: the store for a new one, or the thread to continue
#[derive(Default)]
pub struct Thread {
    pub store: Option<ThreadStore>,
    pub resume: Option<Resume>,
    /// Let other clients attach while it runs
    pub serve: bool,
}

/// How a run uses another process
#[derive(Debug, Clone, Copy)]
pub struct Remote {
    /// Start a background process if nobody has the thread
    pub start: bool,
    /// Leave once the task has started
    pub detach: bool,
}

/// Everything about a run that's decided before it starts
pub struct Options {
    pub model: &'static Model,
    pub effort: Option<&'static str>,
    pub format: OutputFormat,
    pub allow_risky: bool,
    pub max_turns: Option<u32>,
    pub verbose: bool,
    /// `--allow` and `--allow-write`
    pub open: Vec<Opening>,
    pub no_sandbox: bool,
}

/// What the flags open. A path is from here, wherever the thread's folder is
pub fn openings(read: &[String], write: &[String]) -> Vec<Opening> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let opening = |what: &String, write: bool| {
        let named = Group::find(what).is_some() || what.starts_with(['$', '~', '/']);
        Opening {
            what: match named {
                true => what.clone(),
                false => cwd.join(what).to_string_lossy().into_owned(),
            },
            write,
            until: Until::Once,
        }
    };
    let read = read.iter().map(|what| opening(what, false));
    let write = write.iter().map(|what| opening(what, true));
    read.chain(write).collect()
}

impl Options {
    /// The session for this run: the chosen model and effort, and the policies that stand in for a user
    fn config(
        &self,
        prompt: SessionPrompt,
        skills: crate::skills::SkillCatalog,
    ) -> session::Config {
        let mut config = session::Config::new(&crate::llm::REGISTRY, prompt, skills);
        config.model = self.model;
        config.effort = self.effort;
        // Its model is the one chosen for it (the thread's by default)
        config.thread_model = false;
        config.approval = self.approval();
        config.max_requests = self.max_turns;
        config
    }

    fn approval(&self) -> ApprovalPolicy {
        if self.allow_risky {
            ApprovalPolicy::Allow
        } else {
            ApprovalPolicy::DenyContinue
        }
    }
}

/// The state of one headless run: counters for the result, and where output goes
pub struct Run<'a, O: Write, E: Write> {
    options: &'a Options,
    out: O,
    err: E,
    started: Instant,
    /// The text of the last reply: the result
    result: String,
    /// Model requests made. A compaction's don't count: it isn't a step of the task
    turns: u32,
    /// The session's number for the last one. One that is made again in another way keeps it
    request: u32,
    tool_calls: u32,
    /// Billed DeepSeek web searches and fetches, priced on top of the model's tokens
    web_requests: u64,
    /// Tokens by model, as each has its price: sub-agents can have another one than the run
    usage: Vec<(String, Price, Usage)>,
    /// The sub-agents it started. A thread that others use too may have more: they aren't this run's
    agents: HashSet<u64>,
    error: Option<String>,
    /// Tool names of the calls seen in replies, by id, to name their results
    calls: HashMap<String, String>,
    /// The closed things that were named already
    closed: HashSet<Refused>,
    /// Why each approval was needed, by approval id
    reasons: HashMap<u64, String>,
    /// The thread, once it exists and is saved: the result names it so it can be continued
    thread: Option<ThreadId>,
    /// What the turn changed
    changes: Option<Changes>,
}

impl<'a, O: Write, E: Write> Run<'a, O, E> {
    pub fn new(options: &'a Options, out: O, err: E) -> Self {
        Self {
            options,
            out,
            err,
            started: Instant::now(),
            result: String::new(),
            turns: 0,
            request: 0,
            tool_calls: 0,
            web_requests: 0,
            usage: Vec::new(),
            agents: HashSet::new(),
            error: None,
            calls: HashMap::new(),
            closed: HashSet::new(),
            reasons: HashMap::new(),
            thread: None,
            changes: None,
        }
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

    /// What commands can reach. `info`: None from a process that has no sandbox
    fn sandbox(&mut self, info: Option<&Info>) {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let shown = |what: &str| match what.starts_with('/') {
            true => tilde(std::path::Path::new(what), home.as_deref()),
            false => what.to_string(),
        };
        let state = match info.map(|info| info.state) {
            Some(State::On) if self.options.no_sandbox => State::Off,
            Some(state) => state,
            None => State::Unavailable,
        };
        let mut open: Vec<Opening> = match state {
            State::On => info.map(|info| info.open.clone()).unwrap_or_default(),
            _ => Vec::new(),
        };
        if state == State::On {
            open.extend(self.options.open.iter().cloned());
        }
        for opening in &mut open {
            opening.what = shown(&opening.what);
        }
        self.stream(&Event::Sandbox { state, open: &open });
        // Why there is none on this system is among the warnings
        let is_off = matches!(state, State::Off | State::OffForGood);
        if is_off || info.is_none() {
            let _ = writeln!(
                self.err,
                "capy: warning: no sandbox, commands can reach all your files"
            );
        }
        if !open.is_empty() {
            let name = |opening: &Opening| {
                let how = match (opening.what.starts_with(['/', '~']), opening.write) {
                    (false, _) => "",
                    (true, false) => " (read)",
                    (true, true) => " (write)",
                };
                format!("{}{how}", opening.what)
            };
            let names: Vec<String> = open.iter().map(name).collect();
            let _ = writeln!(
                self.err,
                "capy: open besides this project: {}",
                names.join(", ")
            );
        }
    }

    /// Say once for each thing that it was closed, and how to open it
    fn refused(&mut self, refused: &Refused) {
        if !self.closed.insert(refused.clone()) {
            return;
        }
        let Refused { what, write, never } = refused;
        self.stream(&Event::AccessRefused {
            what,
            write: *write,
        });
        let flag = if *write { "--allow-write" } else { "--allow" };
        // As it can be pasted into a shell
        let plain = |c: char| c.is_alphanumeric() || "/~._-+@:,".contains(c);
        let quoted = match what.chars().all(plain) {
            true => what.clone(),
            false => match what.strip_prefix("~/") {
                Some(rest) => format!("~/'{}'", rest.replace('\'', r"'\''")),
                None => format!("'{}'", what.replace('\'', r"'\''")),
            },
        };
        let _ = match never {
            Some(why) => writeln!(self.err, "capy: closed: {what}: {why}"),
            None if what.starts_with('$') => writeln!(
                self.err,
                "capy: hidden from commands: {what} (use --allow {quoted})"
            ),
            None => writeln!(
                self.err,
                "capy: closed: {what} is outside this project (use {flag} {quoted})"
            ),
        };
    }

    /// One session event. Returns true when the turn is over and the result can be printed
    pub fn on_event(&mut self, event: &session::Event) -> bool {
        match event {
            session::Event::ThreadStarted { id, saved } => {
                self.thread = saved.then_some(*id);
            }
            session::Event::RequestStarted { request, .. } if *request == self.request => {}
            session::Event::Compacted {
                trigger,
                tokens_before,
                tokens_after,
                ..
            } => {
                self.stream(&Event::Compaction {
                    trigger: *trigger,
                    tokens_before: *tokens_before,
                    tokens_after: *tokens_after,
                });
                if self.verbose() {
                    let _ = writeln!(
                        self.err,
                        "capy: compacted the conversation: {} → ~{} tokens",
                        format_short(*tokens_before),
                        format_short(*tokens_after)
                    );
                }
            }
            session::Event::Notice {
                level: Level::Warn | Level::Error,
                show: Show::Message,
                text,
            } => {
                let text = text.trim_start_matches('⚠').trim();
                let _ = writeln!(self.err, "capy: warning: {text}");
            }
            // Told to everybody: a run that seems to hang is worse than a line too many
            session::Event::Retry { retry: Some(retry) } => {
                self.stream(&Event::Retry(retry));
                let RetryInfo {
                    reason,
                    attempt,
                    of,
                    ..
                } = retry;
                let wait = in_words(retry.wait());
                let _ = writeln!(
                    self.err,
                    "capy: {reason}; next try in {wait} ({attempt} of {of})"
                );
            }
            session::Event::RequestStarted { request, .. } => {
                self.request = *request;
                self.turns += 1;
                self.stream(&Event::Request { turn: self.turns });
            }
            session::Event::Usage {
                model,
                usage,
                web_requests,
                price,
                agent,
                ..
            } if agent.is_none_or(|id| self.agents.contains(&id)) => {
                match self.usage.iter_mut().find(|(name, ..)| name == model) {
                    Some((_, _, sum)) => sum.add(*usage),
                    None => self.usage.push((model.clone(), *price, *usage)),
                }
                // A billed DeepSeek search or fetch: part of the run's cost
                self.web_requests += web_requests;
            }
            session::Event::TaskStarted { task } => {
                if let Some(agent) = &task.agent {
                    self.agents.insert(task.id);
                    self.stream(&Event::AgentStarted {
                        id: task.id,
                        title: &task.command,
                        kind: &agent.kind,
                        model: &agent.model,
                    });
                }
            }
            session::Event::TaskEnded { task } if self.agents.contains(&task.id) => {
                if let Some(agent) = &task.agent {
                    self.agent_ended(task, agent);
                }
            }
            session::Event::Reply {
                text,
                stop,
                tool_calls,
            } => {
                if !text.is_empty() {
                    self.stream(&Event::Assistant { text, stop });
                }
                if self.verbose() {
                    // The final reply goes to stdout; text alongside tool calls is progress
                    if !tool_calls.is_empty() && !text.trim().is_empty() {
                        let _ = writeln!(self.err, "{}", text.trim());
                    }
                    if let Some(notice) = stop_notice(stop) {
                        let _ = writeln!(self.err, "capy: {notice}");
                    }
                }
                for call in tool_calls {
                    self.tool_calls += 1;
                    self.stream(&Event::ToolCall {
                        id: &call.id,
                        name: &call.name,
                        arguments: &call.arguments,
                    });
                    if self.verbose() {
                        let _ = writeln!(self.err, "→ {}", one_line(&call.title));
                    }
                    self.calls.insert(call.id.clone(), call.name.clone());
                }
                self.result = text.clone();
            }
            session::Event::ApprovalRequested(approval) => {
                self.reasons
                    .insert(approval.approval_id, approval.reason.clone());
            }
            session::Event::ApprovalResolved {
                approval_id,
                call_id,
                allowed,
                ..
            } => {
                let reason = self.reasons.remove(approval_id).unwrap_or_default();
                let name = self.calls.get(call_id).cloned().unwrap_or_default();
                self.stream(&Event::Approval {
                    id: call_id,
                    name: &name,
                    reason: &reason,
                    decision: if *allowed { "allowed" } else { "denied" },
                });
                if *allowed {
                    if self.verbose() {
                        let _ = writeln!(self.err, "capy: allowed {name}: {reason}");
                    }
                } else {
                    let _ = writeln!(
                        self.err,
                        "capy: denied {name}: {reason} (use --allow-risky)"
                    );
                }
            }
            session::Event::ToolResult {
                call_id,
                is_error,
                summary,
                closed,
                ..
            } => {
                for refused in closed {
                    self.refused(refused);
                }
                let summary = summary.as_deref().map(one_line);
                let name = self.calls.get(call_id).cloned();
                let event = Event::ToolResult {
                    id: call_id,
                    name: name.as_deref(),
                    is_error: *is_error,
                    summary: summary.as_deref(),
                };
                self.stream(&event);
                if self.verbose()
                    && let Some(summary) = summary.filter(|s| !s.is_empty())
                {
                    let _ = writeln!(self.err, "  {summary}");
                }
            }
            session::Event::TurnEnded {
                error,
                outcome,
                changes,
                ..
            } => {
                self.changes = changes.as_deref().cloned();
                if self.verbose()
                    && let Some(changes) = &self.changes
                {
                    let _ = writeln!(self.err, "{}", changes.line());
                }
                self.error = error.clone().or(match outcome {
                    // A signal is handled in follow: this was someone else
                    Outcome::Cancelled => Some("the run was cancelled by another client".into()),
                    Outcome::Interrupted => {
                        Some("interrupted: the process running this thread stopped".into())
                    }
                    Outcome::Completed | Outcome::Failed => None,
                });
                return true;
            }
            // Text deltas and tool-call starts are for live display; the complete reply follows
            _ => {}
        }
        false
    }

    fn agent_ended(&mut self, task: &TaskInfo, agent: &AgentInfo) {
        self.stream(&Event::AgentEnded {
            id: task.id,
            title: &task.command,
            kind: &agent.kind,
            state: match (task.state, &agent.error) {
                (TaskState::Finished, None) => "finished",
                (TaskState::Finished, Some(_)) => "failed",
                _ => "stopped",
            },
            partial: agent.limit.is_some(),
            requests: agent.requests,
            usage: agent.usage.into(),
            duration_ms: task.elapsed_ms.unwrap_or_default(),
            error: agent.error.as_deref(),
        });
        if self.verbose() {
            let _ = writeln!(
                self.err,
                "capy: agent {} {} · {} tokens: {}",
                task.id,
                one_line(&task.outcome()),
                format_short(agent.usage.total()),
                task.command
            );
        }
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

    /// A signal: the turn was cancelled, or never started. `code`: what to exit with
    pub fn interrupted(mut self, code: u8) -> Exit {
        self.error = Some("interrupted".into());
        self.report(Exit::Interrupted(code))
    }

    /// The run couldn't go on (the session refused the prompt or stopped)
    fn failed(mut self, error: String) -> Exit {
        self.error = Some(error);
        self.report(Exit::Failed)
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
        let mut usage = Usage::default();
        for (_, _, of_model) in &self.usage {
            usage.add(*of_model);
        }
        let models = self.usage.iter().map(|(name, price, usage)| ModelUsage {
            name,
            usage: *usage,
            price: *price,
        });
        let models: Vec<ModelUsage<'_>> = models.collect();
        // Only a fully priced run gets a cost: a partial sum would look like the whole bill.
        // Rounded to a millionth of a cent so float noise doesn't show
        let cost_usd = match total_cost(&models, self.web_requests) {
            Cost::Exact(usd) => Some((usd * 1e8).round() / 1e8),
            _ => None,
        };
        Event::Result {
            result: &self.result,
            model: self.options.model.name(),
            effort: self.options.effort,
            turns: self.turns,
            tool_calls: self.tool_calls,
            agents: self.agents.len(),
            usage: usage.into(),
            cost_usd,
            duration_ms: self.started.elapsed().as_millis() as u64,
            changes: self.changes.as_ref().map(ChangesOut::from),
            is_error: self.error.is_some(),
            error: self.error.as_deref(),
            thread_id: self.thread.map(|id| id.to_string()),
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
    /// What commands and file tools can reach besides the project
    Sandbox {
        state: State,
        open: &'a [Opening],
    },
    AccessRefused {
        what: &'a str,
        write: bool,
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
    AgentStarted {
        id: u64,
        title: &'a str,
        kind: &'a str,
        model: &'a str,
    },
    AgentEnded {
        id: u64,
        title: &'a str,
        kind: &'a str,
        state: &'a str,
        /// It had to stop at a limit, so its report isn't all it was asked for
        partial: bool,
        requests: u32,
        usage: UsageCounts,
        duration_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<&'a str>,
    },
    /// `reason`, `wait_ms`, `attempt`, `of`
    Retry(&'a RetryInfo),
    Compaction {
        trigger: Trigger,
        tokens_before: u64,
        tokens_after: u64,
    },
    Result {
        result: &'a str,
        model: String,
        effort: Option<&'a str>,
        turns: u32,
        tool_calls: u32,
        /// Sub-agents started. `usage` and `cost_usd` include them, `turns` and `tool_calls` don't
        agents: usize,
        usage: UsageCounts,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
        duration_ms: u64,
        /// What the run changed in the files
        #[serde(skip_serializing_if = "Option::is_none")]
        changes: Option<ChangesOut<'a>>,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<&'a str>,
        /// The saved thread this run is part of: `capy -p --resume ID` continues it
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },
}

/// [`Changes`] with every field that a script asks for, also when nothing is known
#[derive(Serialize)]
struct ChangesOut<'a> {
    files: usize,
    added: u64,
    removed: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    at_least: bool,
    check: Option<CheckOut<'a>>,
}

#[derive(Serialize)]
struct CheckOut<'a> {
    command: &'a str,
    ok: Option<bool>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    running: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    changed_files: bool,
}

impl<'a> From<&'a Changes> for ChangesOut<'a> {
    fn from(changes: &'a Changes) -> Self {
        let check = changes.check.as_ref().map(|check| CheckOut {
            command: &check.command,
            ok: check.ok,
            running: check.running,
            changed_files: check.changed_files,
        });
        Self {
            files: changes.files,
            added: changes.added,
            removed: changes.removed,
            at_least: changes.at_least,
            check,
        }
    }
}

#[derive(Serialize)]
struct UsageCounts {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
}

impl From<Usage> for UsageCounts {
    fn from(usage: Usage) -> Self {
        Self {
            input: usage.input,
            output: usage.output,
            cache_read: usage.cache_read,
            cache_write: usage.cache_write,
        }
    }
}

/// Serializing these plain structs can't fail
fn to_line(event: &Event) -> String {
    serde_json::to_string(event).expect("events serialize")
}

/// The notice for a reply that didn't end normally, by its stop reason's wire name
fn stop_notice(stop: &str) -> Option<&'static str> {
    match stop {
        "max_tokens" => Some("the reply hit the output limit and was cut off"),
        "refusal" => Some("the model refused to answer"),
        _ => None,
    }
}

/// Tool descriptions and summaries can span lines (a multi-line command); progress stays one line per row
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Tell the user something on stderr. Not eprintln!, which panics when nobody reads it any more: then the run would end
/// without stopping its commands
pub fn say(text: impl std::fmt::Display) {
    let _ = writeln!(io::stderr(), "capy: {text}");
}

/// The code to exit with. SIGINT's if no signal came
fn signal_code() -> u8 {
    signals::exit_code().unwrap_or(130)
}

/// Do this unless a signal comes first
async fn unless_signalled<T>(work: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        () = signals::wait() => None,
        done = work => Some(done),
    }
}

/// The result of a run that has no session yet. `thread`: the one it would have continued
fn before_the_session(
    options: &Options,
    thread: Option<ThreadId>,
    end: impl FnOnce(Run<'_, io::Stdout, io::Stderr>) -> Exit,
) -> Exit {
    let mut run = Run::new(options, io::stdout(), io::stderr());
    run.thread = thread;
    run.start(&std::env::current_dir().unwrap_or_default());
    end(run)
}

/// Refuse a run that has no key before it makes a thread or adds to one. `resumed`: the thread it would continue
pub fn check_key(options: &Options, resumed: Option<ThreadId>, detach: bool) -> Option<Exit> {
    if session::key_status(options.model) != KeyStatus::Missing {
        return None;
    }
    let problem = options.model.no_key().to_string();
    if detach {
        // Its output is the thread's id, or nothing
        say(problem);
        return Some(Exit::Failed);
    }
    Some(before_the_session(options, resumed, |run| {
        run.failed(problem)
    }))
}

/// Run one task with a real session, stdout, stderr and signals. [`signals::watch`] comes before
pub fn run(options: Options, thread: Thread, prompt: String, warning: Option<&str>) -> Exit {
    if let Some(warning) = warning {
        warn(warning);
    }
    let Some(runtime) = start_runtime() else {
        return Exit::Failed;
    };
    // MCP servers, like the TUI's: process-wide, started by the process that hosts the session. A one-shot run
    // can't use a server that connects later, so wait until each has connected or failed (bounded by its
    // startup_timeout_sec) before the first request
    let mcp = crate::mcp::start(runtime.handle());
    if let Some(warning) = &mcp.warning {
        warn(warning);
    }
    while crate::mcp::connecting() && !signals::came() {
        std::thread::sleep(Duration::from_millis(50));
    }
    for notice in mcp.notices.try_iter() {
        if let crate::mcp::Notice::Failed { server, reason } = notice {
            warn(&format!("MCP server {server} failed: {reason}"));
        }
    }
    let exit = if signals::came() {
        let resumed = thread.resume.as_ref().map(Resume::id);
        before_the_session(&options, resumed, |run| run.interrupted(signal_code()))
    } else {
        drive(&runtime, options, thread, prompt)
    };
    // Stop stdio servers before exiting, as the TUI does
    runtime.block_on(crate::mcp::shutdown());
    if signals::came() {
        // Dropping it would wait for a tool that can't be interrupted, like one that reads a pipe
        runtime.shutdown_background();
    }
    exit
}

fn start_runtime() -> Option<tokio::runtime::Runtime> {
    tokio::runtime::Runtime::new()
        .inspect_err(|e| say(format!("couldn't start the async runtime: {e}")))
        .ok()
}

/// The TUI's warnings start with a sign; on stderr it is a word
fn warn(warning: &str) {
    say(format!(
        "warning: {}",
        warning.trim_start_matches('⚠').trim()
    ));
}

/// Run one task in another process: the one that has thread `id`, or a new background process. `choose` picks the
/// options from the name and effort of the thread's current model; its error is a usage error. None: nobody has the
/// thread, and `remote` doesn't say to start a process for it
pub fn run_remote(
    store: &ThreadStore,
    id: Option<ThreadId>,
    prompt: &str,
    remote: Remote,
    choose: impl Fn(&str, Option<&str>) -> Result<Options, String>,
) -> Option<Exit> {
    let failed = |e: String| {
        say(e);
        Some(Exit::Failed)
    };
    if !remote.start && !id.is_some_and(|id| store.is_live(id)) {
        return None;
    }
    let target = match id {
        Some(id) => spawn::Target::existing(store, id),
        None => spawn::Target::new_thread(),
    };
    let target = match target {
        Ok(mut target) => {
            target.exit_when_done = true;
            target
        }
        Err(e) => return failed(e),
    };
    let Some(runtime) = start_runtime() else {
        return Some(Exit::Failed);
    };
    let exit = runtime.block_on(async {
        let hello = Hello::print();
        let open = async {
            if remote.start {
                let opened = spawn::open(store, &target, &hello, Outdated::Announce).await;
                opened.map(Some).map_err(|e| e.to_string())
            } else {
                spawn::join(store, &target, &hello, Outdated::Announce).await
            }
        };
        let mut client = match unless_signalled(open).await {
            Some(Ok(Some(client))) => client,
            // It ended just now
            Some(Ok(None)) => return None,
            Some(Err(e)) => return failed(e),
            None if remote.detach => return Some(detach_interrupted()),
            None => {
                // The process that has the thread would have named its model. This is what the thread's files say
                let meta = id.and_then(|id| store.meta(id));
                let known = meta.map(|meta| (meta.model, meta.effort));
                let (model, effort) = known.unwrap_or_default();
                return Some(
                    match choose(&model.unwrap_or_default(), effort.as_deref()) {
                        Ok(options) => {
                            before_the_session(&options, id, |run| run.interrupted(signal_code()))
                        }
                        Err(e) => {
                            say(e);
                            Exit::Usage
                        }
                    },
                );
            }
        };
        for warning in &client.snapshot.warnings {
            warn(warning);
        }
        let current = &client.snapshot.model;
        let name = format!("{}/{}", current.provider, current.id);
        let options = match choose(&name, current.effort.as_deref()) {
            Ok(options) => options,
            Err(e) => {
                say(e);
                return Some(Exit::Usage);
            }
        };
        if remote.detach {
            let detached = unless_signalled(detach(&client, &options, target.id, prompt)).await;
            return Some(detached.unwrap_or_else(detach_interrupted));
        }
        let mut run = Run::new(&options, io::stdout(), io::stderr());
        run.thread = client.snapshot.thread_id;
        run.start(&client.snapshot.workspace_root);
        run.sandbox(client.snapshot.sandbox.as_ref());
        match unless_signalled(get_ready(&client, &options)).await {
            Some(Ok(())) => Some(follow(&mut client, run, prompt).await),
            Some(Err(e)) => Some(run.failed(e)),
            None => Some(run.interrupted(signal_code())),
        }
    });
    if signals::came() {
        // As in run
        runtime.shutdown_background();
    }
    exit
}

/// A signal came before the task was accepted
fn detach_interrupted() -> Exit {
    say("interrupted");
    Exit::Interrupted(signal_code())
}

/// `--detach`: send the task, name the thread, and leave it to its process
async fn detach(client: &Client, options: &Options, id: ThreadId, prompt: &str) -> Exit {
    let started = async {
        get_ready(client, options).await?;
        client
            .request(Command::TurnSend(task(options, prompt)))
            .await
            .map_err(|e| e.message)
    };
    if let Err(e) = started.await {
        say(e);
        return Exit::Failed;
    }
    let line = match options.format {
        OutputFormat::Text => id.to_string(),
        OutputFormat::Json | OutputFormat::StreamJson => {
            serde_json::json!({"type": "detached", "thread": id}).to_string()
        }
    };
    let _ = writeln!(io::stdout(), "{line}");
    Exit::Success
}

/// The prompt as a message. It goes to the model as typed: -p doesn't expand /skill invocations
fn task(options: &Options, prompt: &str) -> TurnSend {
    TurnSend {
        client_msg_id: Some(uuid::Uuid::now_v7().to_string()),
        expand_skills: false,
        approval: Some(options.approval()),
        max_requests: options.max_turns,
        open: options.open.clone(),
        no_sandbox: options.no_sandbox,
        ..TurnSend::text(prompt)
    }
}

/// Before the first request: that process has a key for the model, its MCP servers have connected or failed, and the
/// thread is on this run's model
async fn get_ready(client: &Client, options: &Options) -> Result<(), String> {
    let request = async |command| client.request(command).await.map_err(|e| e.message);
    // Its environment counts, not this one's
    if let Response::Models { models } = request(Command::ModelsList).await?
        && let Some(row) = models.iter().find(|row| {
            row.model.provider == options.model.provider && row.model.id == options.model.id
        })
        && row.key == KeyStatus::Missing
    {
        return Err(options.model.no_key().to_string());
    }
    loop {
        let Response::Status(status) = request(Command::DaemonStatus).await? else {
            break;
        };
        if status.mcp.iter().any(|server| server.state == "connecting") {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        }
        for server in status.mcp {
            if let Some(reason) = server.error {
                warn(&format!("MCP server {} failed: {reason}", server.name));
            }
        }
        break;
    }
    let current = &client.snapshot.model;
    let same = current.provider == options.model.provider
        && current.id == options.model.id
        && current.effort.as_deref() == options.effort;
    if !same {
        let command = Command::SetModel {
            model: options.model.name(),
            effort: options.effort.map(str::to_string),
            save: false,
        };
        request(command).await?;
    }
    Ok(())
}

/// The run itself, once the runtime and MCP servers are up
fn drive(
    runtime: &tokio::runtime::Runtime,
    options: Options,
    thread: Thread,
    prompt: String,
) -> Exit {
    let session_prompt = match SessionPrompt::capture() {
        Ok(session) => session,
        Err(e) => {
            say(format!("can't read the working directory: {e}"));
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
        session_prompt.workspace_root(),
        session_prompt.git_root(),
        crate::paths::Home::from_env().as_ref(),
        home.as_deref(),
        external,
    );
    if let Some(warning) = skills.warning() {
        warn(warning);
    }
    let mut config = options.config(session_prompt, skills);
    // Held here too, so that the thread is still this process's while its socket is removed
    let lock = match (&thread.resume, &thread.store) {
        (Some(resume), _) => Some(resume.lock()),
        // If it can't be locked it can't be saved either: the session says so and goes on
        (None, Some(store)) if thread.serve => store.lock(ThreadId::new()).ok().map(Arc::new),
        _ => None,
    };
    if thread.resume.is_none() {
        config.lock = lock.clone();
    }
    let home = thread.store.as_ref().map(|store| store.home().clone());
    config.store = thread.store;
    config.resume = thread.resume;
    let config = config.sandboxed();
    // Only this run's events are printed: the hello of a print client asks for no replay
    let mut client = match client::embedded(config, Hello::print(), runtime.handle()) {
        Ok(client) => client,
        Err(e) => {
            say(e);
            return Exit::Failed;
        }
    };
    for warning in &client.snapshot.warnings {
        warn(warning);
    }
    let mut run = Run::new(&options, io::stdout(), io::stderr());
    run.thread = client.snapshot.thread_id;
    run.start(&client.snapshot.workspace_root);
    run.sandbox(client.snapshot.sandbox.as_ref());
    runtime.block_on(async move {
        // Without a socket (a sandbox that has none, say) the run is as good, only nobody can watch it
        let hosted = match (home, lock, client.session()) {
            (Some(home), Some(lock), Some(session)) if thread.serve => {
                host::host(&home, lock, session.clone()).ok()
            }
            _ => None,
        };
        let exit = follow(&mut client, run, &prompt).await;
        // Flush the journal and release the thread
        client.close().await;
        if let Some(hosted) = hosted {
            hosted.finish().await;
        }
        exit
    })
}

/// Send the prompt and print the session's events until the turn ends or a signal comes
async fn follow<O: Write, E: Write>(
    client: &mut Client,
    mut run: Run<'_, O, E>,
    prompt: &str,
) -> Exit {
    if signals::came() {
        return run.interrupted(signal_code());
    }
    let send = task(run.options, prompt);
    let own = match client.request(Command::TurnSend(send)).await {
        Ok(Response::Turn { turn }) => turn,
        Ok(_) => return run.failed("the session didn't start a turn".into()),
        Err(e) => return run.failed(e.message),
    };
    // Another client of the thread's daemon may have finished a turn since this one attached: that isn't ours
    let mut started = false;
    let mut wanted = |event: &session::Event| {
        started |= matches!(event, session::Event::TurnStarted { turn, .. } if *turn == own);
        started || matches!(event, session::Event::ThreadStarted { .. })
    };
    loop {
        tokio::select! {
            update = client.updates.recv() => match update {
                Some(Update::Event(envelope)) => {
                    if wanted(&envelope.event) && run.on_event(&envelope.event) {
                        return run.finish();
                    }
                },
                // What was missed follows as events
                Some(Update::Reconnecting | Update::Restored(_)) => {}
                Some(Update::Down(Down::Failed(problem))) => return run.failed(problem),
                Some(Update::Down(Down::Stopped(_) | Down::Gone)) | None => {
                    return run.failed("the process running this thread was stopped".into());
                }
            },
            () = signals::wait() => {
                // Like Esc in the TUI. The session stops the agent and waits until it has dropped what it held,
                // killing a running shell command and all it started, before it replies
                let stopped = async {
                    if client.request(Command::TurnCancel).await.is_err() {
                        return;
                    }
                    // What happened until then, like what the sub-agents used, belongs in the result
                    while let Some(update) = client.updates.recv().await {
                        match update {
                            Update::Event(envelope) => {
                                if wanted(&envelope.event) && run.on_event(&envelope.event) {
                                    return;
                                }
                            }
                            Update::Down(_) => return,
                            _ => {}
                        }
                    }
                };
                let _ = tokio::time::timeout(CANCELLING, stopped).await;
                return run.interrupted(signal_code());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentEvent;
    use crate::llm::{
        AssistantContent, AssistantMessage, Message, StopReason, StreamEvent, ToolCall, ToolResult,
    };
    use crate::session::{MAX_DENIALS, ManualRun};
    use crate::skills::SkillCatalog;
    use serde_json::json;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::oneshot;

    fn options(format: OutputFormat) -> Options {
        Options {
            model: crate::llm::find("deepseek/deepseek-flash").unwrap(),
            effort: Some("high"),
            format,
            allow_risky: false,
            max_turns: None,
            verbose: false,
            open: Vec::new(),
            no_sandbox: false,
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

    /// What the session did after an agent event, as seen from outside
    #[derive(Debug, PartialEq, Eq)]
    enum Step {
        /// Still in the same agent run
        More,
        /// The run ended because of a denial: the session started another one with the history so far
        Again,
        /// The turn ended (successfully or with an error): the result can be printed
        Finished,
        /// The session stopped the running agent (--max-turns) and ended the turn
        Stop,
    }

    /// A real session for `options`, whose agent runs the test drives by hand, and a Run printing its events
    struct Harness<'a, O: Write, E: Write> {
        _runtime: tokio::runtime::Runtime,
        client: Client,
        runs: std::sync::mpsc::Receiver<ManualRun>,
        /// The agent run in progress
        agent: Option<UnboundedSender<AgentEvent>>,
        run: Run<'a, O, E>,
        finished: bool,
    }

    impl<'a, O: Write, E: Write> Harness<'a, O, E> {
        /// Start the session and send it the prompt "task"
        fn new(options: &'a Options, out: O, err: E) -> Self {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let prompt = SessionPrompt::capture().unwrap();
            let mut config = options.config(prompt, SkillCatalog::default());
            let (manual, runs) = std::sync::mpsc::channel();
            config.manual = Some(manual);
            let client = client::embedded(config, Hello::print(), runtime.handle()).unwrap();
            let send = TurnSend {
                expand_skills: false,
                ..TurnSend::text("task")
            };
            client.blocking(Command::TurnSend(send)).unwrap();
            let agent = runs.try_recv().ok().map(|run| run.events);
            let mut harness = Self {
                _runtime: runtime,
                client,
                runs,
                agent,
                run: Run::new(options, out, err),
                finished: false,
            };
            harness.forward();
            harness
        }

        /// Hand the Run what the session has emitted. Returns true once the turn is over
        fn forward(&mut self) -> bool {
            for envelope in self.client.drain_envelopes() {
                self.finished |= self.run.on_event(&envelope.event);
            }
            self.finished
        }

        /// Send one event as the agent, and see what the session did with it
        fn feed(&mut self, event: AgentEvent) -> Step {
            if self.finished {
                return Step::Finished;
            }
            let done = matches!(event, AgentEvent::Done);
            if let Some(agent) = &self.agent {
                let _ = agent.send(event);
            }
            self.client.sync();
            if self.forward() {
                return if done { Step::Finished } else { Step::Stop };
            }
            if !done {
                return Step::More;
            }
            self.agent = self.runs.try_recv().ok().map(|run| run.events);
            assert!(self.agent.is_some(), "the turn neither ended nor went on");
            Step::Again
        }

        fn history(&self) -> Vec<Message> {
            self.client.history()
        }
    }

    struct Output {
        exit: Exit,
        out: String,
        err: String,
        steps: Vec<Step>,
    }

    /// Feed events to a session until it says the turn is over, then finish the Run
    fn drive(options: &Options, events: Vec<AgentEvent>) -> Output {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut harness = Harness::new(options, &mut out, &mut err);
        let mut steps = Vec::new();
        for event in events {
            if harness.finished {
                break;
            }
            let step = harness.feed(event);
            if step != Step::More {
                steps.push(step);
            }
        }
        let exit = harness.run.finish();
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
        assert_eq!(Exit::Interrupted(130).code(), 130);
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
        let mut run = Run::new(&options, &mut out, Vec::new());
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
                opens: Vec::new(),
                reply: answer,
            },
        ]
    }

    #[test]
    fn risky_calls_are_denied_and_the_run_carries_on() {
        let options = options(OutputFormat::StreamJson);
        let (answer, decision) = oneshot::channel();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut run = Harness::new(&options, &mut out, &mut err);
        for event in risky_turn(answer) {
            assert_eq!(run.feed(event), Step::More);
        }
        assert_eq!(decision.blocking_recv(), Ok(false));
        // What run_calls sends after a denial
        run.feed(result("r1", "The user denied this action", true));
        run.feed(result(
            "r2",
            "Not run: the user denied an earlier action",
            true,
        ));
        // The turn ended on a denial, so the model gets another request with the results
        assert_eq!(run.feed(AgentEvent::Done), Step::Again);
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
            run.feed(event);
        }
        assert_eq!(run.feed(AgentEvent::Done), Step::Finished);
        assert_eq!(run.run.finish(), Exit::Success);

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
        let mut run = Harness::new(&options, &mut out, &mut err);
        for round in 1..=MAX_DENIALS {
            let (answer, _decision) = oneshot::channel();
            for event in risky_turn(answer) {
                run.feed(event);
            }
            run.feed(result("r1", "The user denied this action", true));
            let step = run.feed(AgentEvent::Done);
            let expected = if round < MAX_DENIALS {
                Step::Again
            } else {
                Step::Finished
            };
            assert_eq!(step, expected, "round {round}");
        }
        assert_eq!(run.run.finish(), Exit::Failed);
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
        let mut run = Harness::new(&options, &mut out, &mut err);
        run.feed(AgentEvent::RequestStart);
        assert_eq!(run.run.interrupted(130), Exit::Interrupted(130));
        assert_eq!(String::from_utf8(err).unwrap(), "capy: interrupted\n");
        let result = &lines(&String::from_utf8(out).unwrap())[0];
        assert_eq!(result["error"], "interrupted");
        assert_eq!(result["is_error"], true);
    }

    #[test]
    fn each_model_has_its_own_price_and_other_peoples_agents_do_not_count() {
        let options = options(OutputFormat::Json);
        let mut out = Vec::new();
        let mut run = Run::new(&options, &mut out, io::sink());
        let price = |usd: Option<f64>| Price {
            input: usd,
            ..Price::default()
        };
        let usage =
            |model: &str, input: u64, usd: Option<f64>, agent: Option<u64>| session::Event::Usage {
                model: model.into(),
                id: model.into(),
                usage: Usage {
                    input,
                    ..Usage::default()
                },
                web_requests: 0,
                price: price(usd),
                agent,
            };
        let started = json!({"id": 2, "command": "x", "call_id": "c", "state": "running", "started_ms": 0,
                             "agent": AgentInfo::default()});
        let started = serde_json::from_value(started).unwrap();
        run.on_event(&session::Event::TaskStarted { task: started });
        run.on_event(&usage("big", 1_000_000, Some(3.0), None));
        run.on_event(&usage("small", 2_000_000, Some(0.5), Some(2)));
        run.on_event(&usage("big", 1_000_000, Some(3.0), Some(2)));
        // It was started in the TUI that has the thread
        run.on_event(&usage("small", 5_000_000, Some(0.5), Some(1)));
        let result = |run: &Run<'_, _, _>| -> Value {
            serde_json::from_str(&to_line(&run.result_event())).unwrap()
        };
        let sum = result(&run);
        assert_eq!((&sum["agents"], &sum["cost_usd"]), (&json!(1), &json!(7.0)));
        assert_eq!(sum["usage"]["input"], 4_000_000);
        // One model without a price: no sum that looks like the whole bill
        run.on_event(&usage("own", 1, None, Some(2)));
        assert!(result(&run).get("cost_usd").is_none());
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
