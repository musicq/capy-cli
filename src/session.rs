//! The engine: one conversation's state and its turn loop, independent of how it's shown.
//!
//! A [`Session`] owns what the TUI used to own for the conversation: the history sent to the model, the frozen
//! prompt snapshot and skill catalog, the model and per-model efforts, usage totals, the running turn and a
//! pending approval. Front ends talk to it only through a [`Client`]: they send [`Command`]s and read [`Event`]s.
//! Both are serde types shaped like the daemon protocol (docs/design/daemon.md, section 4.4), so a later phase can
//! put them on a socket unchanged. Here they travel over in-process tokio channels.
//!
//! The session runs as a tokio task. A turn is one or more runs of the agent loop (agent::run_turn): the agent
//! reports what happens through AgentEvents, and the session folds them into the history and turns them into
//! Events with the display text (tools::describe and friends) already filled in, so clients never call the tools.
//!
//! Approvals are state, not a question a client must answer: the session announces one with
//! `approval_requested`, holds the agent's oneshot, and resolves it when any client answers (or the policy does).
//! The headless policies live here too: `deny-continue` (deny what would ask, tell the model why, keep going,
//! give up after [`MAX_DENIALS`]) and `max_requests`.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::agent::{self, AgentEvent};
use crate::llm::{
    Message, Model, Price, Registry, StopReason, StreamEvent, ToolCall, ToolResult, Usage,
    UserContent,
};
use crate::prompt::SessionPrompt;
use crate::skills::{self, SkillCatalog};
use crate::tools;

/// Under `deny-continue`, after this many denied actions the model is clearly stuck on something it can't do
/// here; stop paying for it
pub const MAX_DENIALS: u32 = 8;

// ---------------------------------------------------------------------------------------------------------------
// Requests

/// What a client asks the session to do. Serialized as `{"method": "turn.send", "params": {…}}`; the request id of
/// the wire format belongs to the transport, which pairs each command with its reply
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum Command {
    /// Start a turn with a user message. Errors: `busy`, `no_vision`, `skill_failed`
    #[serde(rename = "turn.send")]
    TurnSend(TurnSend),
    /// Stop the running turn. A no-op when idle
    #[serde(rename = "turn.cancel")]
    TurnCancel,
    /// Answer the pending approval. Error `stale` if it was already answered or the turn ended
    #[serde(rename = "approval.answer")]
    ApprovalAnswer { approval_id: u64, allow: bool },
    /// Switch model and/or effort. `effort: None` keeps the model's current effort. With `save`, also remember the
    /// choice in config.toml for the next start. Errors: `busy`, `unknown_model`, `bad_effort`
    #[serde(rename = "thread.set_model")]
    SetModel {
        model: String,
        effort: Option<String>,
        save: bool,
    },
    /// The rows of the model picker
    #[serde(rename = "models.list")]
    ModelsList,
    /// Markdown for `/config`, `/skills`, `/mcp`: the session's view is the one in effect
    #[serde(rename = "info.get")]
    InfoGet { topic: Topic },
    #[serde(rename = "ping")]
    Ping,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnSend {
    /// Lets a client re-send after a reconnect without sending twice (used from phase 2 on)
    #[serde(default)]
    pub client_msg_id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub images: Vec<ImageIn>,
    /// Expand a `/skill args` message into the skill's instructions. `capy -p` sends its prompt as is
    #[serde(default = "yes")]
    pub expand_skills: bool,
}

fn yes() -> bool {
    true
}

impl TurnSend {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            client_msg_id: None,
            text: text.into(),
            images: Vec::new(),
            expand_skills: true,
        }
    }
}

/// An attached image: base64 data as the model gets it, and its size for the label on screen
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageIn {
    pub mime: String,
    pub data: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Topic {
    Config,
    Skills,
    Mcp,
}

/// A successful reply. Untagged: the client knows which command it sent
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Response {
    Turn { turn: u64 },
    ModelSet(ModelSet),
    Models { models: Vec<ModelRow> },
    Info { markdown: String },
    Empty {},
}

/// The reply to `thread.set_model`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSet {
    pub model: ModelInfo,
    pub key: KeyStatus,
    /// Saving the choice failed. The switch itself happened
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_error: Option<String>,
}

/// A failed command. `message` is the text a client shows as is
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandError {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Busy,
    NoVision,
    SkillFailed,
    Stale,
    UnknownModel,
    BadEffort,
    /// The session is gone (only in process: the transport reports it)
    Closed,
}

impl CommandError {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn busy() -> Self {
        Self::new(ErrorCode::Busy, "Wait until this reply finishes")
    }
}

pub type CommandResult = Result<Response, CommandError>;

// ---------------------------------------------------------------------------------------------------------------
// Events

/// What the session tells its clients. Serialized as `{"event": "text_delta", "data": {…}}`.
/// Durable events (see [`Event::is_durable`]) are the ones a journal will record and replay
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum Event {
    TurnStarted {
        turn: u64,
        model: String,
        effort: Option<String>,
    },
    /// The user message as the screen shows it (images as labels, a skill invocation as typed).
    /// Clients draw it when this arrives, so every client shows the same order
    UserMessage {
        turn: u64,
        shown: String,
        client_msg_id: Option<String>,
    },
    /// A model request starts. `request` counts from 1 within the turn
    RequestStarted {
        turn: u64,
        request: u32,
    },
    TextDelta {
        text: String,
    },
    ToolCallStarted {
        name: String,
    },
    /// The complete reply of one request: what a client displays. Thinking stays in the session
    Reply {
        text: String,
        stop: String,
        tool_calls: Vec<CallInfo>,
    },
    ApprovalRequested {
        approval_id: u64,
        call_id: String,
        title: String,
        reason: String,
        preview: String,
    },
    ApprovalResolved {
        approval_id: u64,
        call_id: String,
        allowed: bool,
        by: AnsweredBy,
    },
    /// A tool finished, was skipped or denied. summary and detail are None when the call isn't known
    ToolResult {
        call_id: String,
        is_error: bool,
        summary: Option<String>,
        detail: Option<String>,
    },
    /// A usage delta for one model (totals are in the snapshot). A billed web call is `web_requests: 1`
    Usage {
        /// provider/id
        model: String,
        id: String,
        usage: Usage,
        web_requests: u64,
        price: Price,
    },
    TurnEnded {
        turn: u64,
        outcome: Outcome,
        error: Option<String>,
    },
    ModelChanged {
        model: ModelInfo,
    },
    Notice {
        level: Level,
        show: Show,
        text: String,
    },
}

impl Event {
    /// Whether a journal records this event (section 3.2); the others are live-only
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the journal (phase 1b) is the first user")
    )]
    pub fn is_durable(&self) -> bool {
        matches!(
            self,
            Event::TurnStarted { .. }
                | Event::UserMessage { .. }
                | Event::Reply { .. }
                | Event::ApprovalResolved { .. }
                | Event::ToolResult { .. }
                | Event::Usage { .. }
                | Event::TurnEnded { .. }
                | Event::ModelChanged { .. }
        )
    }
}

/// A tool call as clients show it
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallInfo {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    /// tools::describe: which tool, on what
    pub title: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnsweredBy {
    Client,
    Policy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    Failed,
    Cancelled,
    /// Set by journal repair after a crash (phase 1b)
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Show {
    Toast,
    #[allow(
        dead_code,
        reason = "part of the protocol; startup warnings travel in the snapshot for now"
    )]
    Message,
}

/// A model as clients show it: the label, the picker, the effort popup
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub provider: String,
    pub id: String,
    pub effort: Option<String>,
    pub efforts: Vec<String>,
    pub vision: bool,
}

/// One row of `models.list`. Never a key: only whether there is one
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRow {
    #[serde(flatten)]
    pub model: ModelInfo,
    pub key: KeyStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyStatus {
    Found,
    AntLogin,
    Missing,
}

/// What a client needs to draw the thread before any event: the `thread` object of the handshake (section 4.5)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub workspace_root: PathBuf,
    /// Git top level or the workspace root: groups input history and, later, threads
    pub project_dir: PathBuf,
    pub state: State,
    pub model: ModelInfo,
    pub usage: Vec<UsageRow>,
    pub web_requests: u64,
    pub skills: Vec<SkillInfo>,
    /// Shown once at the top of the message area
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Idle,
    Running,
    Approval,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRow {
    pub model: String,
    pub id: String,
    pub usage: Usage,
    pub price: Price,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
}

/// How a call that would ask for approval is decided
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalPolicy {
    /// Wait for a client to answer (the TUI)
    Ask,
    /// Deny with a message saying nobody can approve, and let the model carry on (`capy -p`)
    DenyContinue,
    /// Allow everything (`capy -p --allow-risky`)
    Allow,
}

/// The stop reason's wire name
pub fn stop_name(stop: &StopReason) -> &str {
    match stop {
        StopReason::EndTurn => "end_turn",
        StopReason::ToolUse => "tool_use",
        StopReason::MaxTokens => "max_tokens",
        StopReason::Refusal => "refusal",
        StopReason::Other(reason) => reason,
    }
}

/// The stop reason back from its wire name
pub fn parse_stop(name: &str) -> StopReason {
    match name {
        "end_turn" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "refusal" => StopReason::Refusal,
        other => StopReason::Other(other.to_string()),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The in-process transport

/// What goes into the session's inbox
enum Inbox {
    Request {
        command: Command,
        reply: oneshot::Sender<CommandResult>,
    },
    /// MCP servers connecting in the background (process-wide, started by the host)
    Mcp(crate::mcp::Notice),
    #[cfg(test)]
    Test(TestOp),
}

/// The client end of a session: send commands, read events. Dropping it ends the session (and its turn)
pub struct Client {
    inbox: mpsc::UnboundedSender<Inbox>,
    /// Events in the order the session emitted them. try_recv suits a draw loop; recv suits async code
    pub events: mpsc::UnboundedReceiver<Event>,
    /// The thread as it was when the client connected
    pub snapshot: Snapshot,
}

impl Client {
    /// Send a command and wait for its reply. Events the session emitted while handling it are already queued
    /// in `events` when this returns
    pub async fn request(&self, command: Command) -> CommandResult {
        let (reply, answer) = oneshot::channel();
        self.send(Inbox::Request { command, reply })?;
        answer.await.unwrap_or_else(|_| Err(closed()))
    }

    /// The same, for synchronous code outside the runtime (the TUI's loop). Panics inside an async context
    pub fn blocking(&self, command: Command) -> CommandResult {
        let (reply, answer) = oneshot::channel();
        self.send(Inbox::Request { command, reply })?;
        answer.blocking_recv().unwrap_or_else(|_| Err(closed()))
    }

    fn send(&self, message: Inbox) -> Result<(), CommandError> {
        self.inbox.send(message).map_err(|_| closed())
    }
}

fn closed() -> CommandError {
    CommandError::new(ErrorCode::Closed, "the session has stopped")
}

/// Everything a session starts with. [`Config::new`] fills in the TUI's defaults
pub struct Config {
    pub registry: &'static Registry,
    pub prompt: SessionPrompt,
    pub skills: SkillCatalog,
    pub model: &'static Model,
    /// The effort for `model`; None keeps the model's default
    pub effort: Option<&'static str>,
    pub approval: ApprovalPolicy,
    /// Stop a turn before its request number `max_requests + 1`
    pub max_requests: Option<u32>,
    pub warnings: Vec<String>,
    /// MCP connection notices to pass on as `notice` events
    pub notices: Option<std::sync::mpsc::Receiver<crate::mcp::Notice>>,
    /// Hand each agent run to a test instead of running the agent loop
    #[cfg(test)]
    pub manual: Option<std::sync::mpsc::Sender<ManualRun>>,
}

impl Config {
    pub fn new(registry: &'static Registry, prompt: SessionPrompt, skills: SkillCatalog) -> Self {
        Self {
            registry,
            prompt,
            skills,
            model: registry.startup(),
            effort: registry.startup_effort(),
            approval: ApprovalPolicy::Ask,
            max_requests: None,
            warnings: Vec::new(),
            notices: None,
            #[cfg(test)]
            manual: None,
        }
    }
}

/// One run of the agent loop handed to a test: send the AgentEvents it would have sent
#[cfg(test)]
pub struct ManualRun {
    pub events: mpsc::UnboundedSender<AgentEvent>,
}

// ---------------------------------------------------------------------------------------------------------------
// The session

pub struct Session {
    registry: &'static Registry,
    prompt: SessionPrompt,
    skills: SkillCatalog,
    model: &'static Model,
    /// Session overrides by provider and model id. The shared registry keeps its defaults
    efforts: HashMap<(&'static str, &'static str), &'static str>,
    /// The conversation sent to the model
    history: Vec<Message>,
    /// Token totals, one entry per model in order of first use
    usage: Vec<(&'static Model, Usage)>,
    web_requests: u64,
    approval: ApprovalPolicy,
    max_requests: Option<u32>,
    turns: u64,
    next_approval: u64,
    running: Option<Running>,
    events: mpsc::UnboundedSender<Event>,
    #[cfg(test)]
    manual: Option<std::sync::mpsc::Sender<ManualRun>>,
}

/// The turn in progress
struct Running {
    turn: u64,
    /// The model serving this turn, so usage is attributed to it even if the model changes later
    model: &'static Model,
    effort: Option<&'static str>,
    /// Model requests made in this turn, over all its agent runs
    requests: u32,
    /// The current agent run's events. A new channel per run: when a run is stopped its receiver is dropped,
    /// so whatever the stopped task still sends goes nowhere
    events: mpsc::UnboundedReceiver<AgentEvent>,
    /// The agent task. None when a test drives the run
    handle: Option<JoinHandle<()>>,
    /// The agent reported an error; the turn fails when the run ends
    error: Option<String>,
    /// Calls seen in this turn's replies, to describe their results
    calls: HashMap<String, ToolCall>,
    /// Calls without a result yet, in reply order: they get one if the turn is cancelled
    unfinished: Vec<String>,
    /// Calls the policy denied, with the reason they needed approval
    denied: HashMap<String, &'static str>,
    /// The policy denied a call in the current agent run
    denied_this_run: bool,
    denials: u32,
    approval: Option<PendingApproval>,
}

struct PendingApproval {
    id: u64,
    call_id: String,
    reply: oneshot::Sender<bool>,
}

impl Session {
    /// Start the session on `runtime` and return its client
    pub fn spawn(config: Config, runtime: &tokio::runtime::Handle) -> Client {
        let (events, events_rx) = mpsc::unbounded_channel();
        let (inbox, inbox_rx) = mpsc::unbounded_channel();
        let Config {
            registry,
            mut prompt,
            skills,
            model,
            effort,
            approval,
            max_requests,
            warnings,
            notices,
            #[cfg(test)]
            manual,
        } = config;
        // Skills are discovered once and their metadata goes into the system prompt
        prompt.set_skills_section(skills.render_prompt_section());
        let mut session = Session {
            registry,
            prompt,
            skills,
            model,
            efforts: HashMap::new(),
            history: Vec::new(),
            usage: Vec::new(),
            web_requests: 0,
            approval,
            max_requests,
            turns: 0,
            next_approval: 0,
            running: None,
            events,
            #[cfg(test)]
            manual,
        };
        if let Some(level) = effort {
            session.set_effort(level);
        }
        let snapshot = session.snapshot(warnings);
        // The MCP channel is a std one: a small thread moves its notices into the inbox
        if let Some(notices) = notices {
            let inbox = inbox.clone();
            std::thread::spawn(move || {
                for notice in notices {
                    if inbox.send(Inbox::Mcp(notice)).is_err() {
                        break;
                    }
                }
            });
        }
        runtime.spawn(session.run(inbox_rx));
        Client {
            inbox,
            events: events_rx,
            snapshot,
        }
    }

    fn snapshot(&self, warnings: Vec<String>) -> Snapshot {
        Snapshot {
            workspace_root: self.prompt.workspace_root().to_path_buf(),
            project_dir: self.prompt.history_dir(),
            state: self.state(),
            model: self.model_info(self.model),
            usage: self.usage_rows(),
            web_requests: self.web_requests,
            skills: self
                .skills
                .skills()
                .iter()
                .map(|skill| SkillInfo {
                    name: skill.name.clone(),
                    description: skill.description.clone(),
                })
                .collect(),
            warnings,
        }
    }

    fn state(&self) -> State {
        match &self.running {
            None => State::Idle,
            Some(running) if running.approval.is_some() => State::Approval,
            Some(_) => State::Running,
        }
    }

    fn usage_rows(&self) -> Vec<UsageRow> {
        self.usage
            .iter()
            .map(|(model, usage)| UsageRow {
                model: model.name(),
                id: model.id.clone(),
                usage: *usage,
                price: model.price,
            })
            .collect()
    }

    async fn run(mut self, mut inbox: mpsc::UnboundedReceiver<Inbox>) {
        enum Next {
            Agent(Option<AgentEvent>),
            Inbox(Option<Inbox>),
        }
        loop {
            let next = tokio::select! {
                // The agent's events first, so a burst is folded in before the next command
                biased;
                event = next_agent_event(&mut self.running) => Next::Agent(event),
                message = inbox.recv() => Next::Inbox(message),
            };
            match next {
                Next::Agent(event) => self.on_agent(event).await,
                Next::Inbox(None) => break,
                Next::Inbox(Some(message)) => {
                    // Whatever the agent sent before this message arrived happened before it: fold it in first,
                    // so a cancel still counts the usage already reported and a reply sees the latest state
                    self.drain_agent().await;
                    self.on_inbox(message).await;
                }
            }
        }
        // Every client is gone: nobody will see the rest of the turn
        if let Some(running) = self.running.take()
            && let Some(handle) = running.handle
        {
            handle.abort();
        }
    }

    async fn drain_agent(&mut self) {
        while let Some(running) = &mut self.running {
            match running.events.try_recv() {
                Ok(event) => self.on_agent(Some(event)).await,
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.on_agent(None).await;
                    break;
                }
            }
        }
    }

    async fn on_inbox(&mut self, message: Inbox) {
        match message {
            Inbox::Request { command, reply } => {
                let result = self.on_command(command).await;
                // The client may have given up waiting; nothing to do then
                let _ = reply.send(result);
            }
            Inbox::Mcp(notice) => self.emit(mcp_notice(notice)),
            #[cfg(test)]
            Inbox::Test(op) => self.on_test(op),
        }
    }

    async fn on_command(&mut self, command: Command) -> CommandResult {
        match command {
            Command::TurnSend(send) => self.send(send),
            Command::TurnCancel => {
                self.stop(Outcome::Cancelled, None, "Cancelled by the user")
                    .await;
                Ok(Response::Empty {})
            }
            Command::ApprovalAnswer { approval_id, allow } => self.answer(approval_id, allow),
            Command::SetModel {
                model,
                effort,
                save,
            } => self.set_model(&model, effort.as_deref(), save),
            Command::ModelsList => Ok(Response::Models {
                models: self
                    .registry
                    .models
                    .iter()
                    .map(|model| ModelRow {
                        model: self.model_info(model),
                        key: key_status(model),
                    })
                    .collect(),
            }),
            Command::InfoGet { topic } => Ok(Response::Info {
                markdown: match topic {
                    Topic::Config => self.registry.describe(),
                    Topic::Skills => self.skills.describe(crate::ui::is_builtin_command),
                    Topic::Mcp => crate::mcp::status(),
                },
            }),
            Command::Ping => Ok(Response::Empty {}),
        }
    }

    /// turn.send: check, expand, record the user message and start the agent
    fn send(&mut self, send: TurnSend) -> CommandResult {
        if self.running.is_some() {
            return Err(CommandError::busy());
        }
        let TurnSend {
            client_msg_id,
            text,
            images,
            expand_skills,
        } = send;
        // A switch can also leave images in the conversation sent on the next turn
        if !self.model.vision && (!images.is_empty() || self.history.iter().any(has_image)) {
            return Err(CommandError::new(
                ErrorCode::NoVision,
                format!(
                    "{} can't see images; use /model to switch to a model with vision",
                    self.model.id
                ),
            ));
        }
        // Slash skill invocation: send the skill's SKILL.md body (plus folder path and args) to the model
        // while the short typed command stays on screen
        let invocation = expand_skills
            .then(|| skills::parse_invocation(&text, &self.skills, crate::ui::is_builtin_command))
            .flatten();
        let model_text = match invocation {
            Some((skill, args)) => match skills::load_invocation_message(skill, args) {
                Ok(expanded) => expanded,
                Err(e) => {
                    return Err(CommandError::new(
                        ErrorCode::SkillFailed,
                        format!("Couldn't load skill {}: {e:#}", skill.name),
                    ));
                }
            },
            None => text.clone(),
        };

        let mut content = Vec::new();
        if !model_text.is_empty() {
            content.push(UserContent::Text(model_text));
        }
        for image in &images {
            content.push(UserContent::Image {
                mime: image.mime.clone(),
                data: image.data.clone(),
            });
        }
        let turn = self.begin_turn();
        self.history.push(Message::User(content));
        self.emit(Event::UserMessage {
            turn,
            shown: shown_text(&text, &images),
            client_msg_id,
        });
        self.start_run();
        Ok(Response::Turn { turn })
    }

    /// Open a turn on the current model and announce it
    fn begin_turn(&mut self) -> u64 {
        self.turns += 1;
        let turn = self.turns;
        let effort = self.effort_for(self.model);
        // A placeholder receiver until start_run gives the turn its first agent run
        let (_, events) = mpsc::unbounded_channel();
        self.running = Some(Running {
            turn,
            model: self.model,
            effort,
            requests: 0,
            events,
            handle: None,
            error: None,
            calls: HashMap::new(),
            unfinished: Vec::new(),
            denied: HashMap::new(),
            denied_this_run: false,
            denials: 0,
            approval: None,
        });
        self.emit(Event::TurnStarted {
            turn,
            model: self.model.name(),
            effort: effort.map(str::to_string),
        });
        turn
    }

    /// Start an agent run of the current turn with the history so far
    fn start_run(&mut self) {
        let system = self.prompt.render(self.running_model());
        let history = self.history.clone();
        let root = self.prompt.workspace_root().to_path_buf();
        #[cfg(test)]
        let manual = self.manual.clone();
        let Some(running) = &mut self.running else {
            return;
        };
        let (tx, events) = mpsc::unbounded_channel();
        running.events = events;
        running.denied_this_run = false;
        running.error = None;
        #[cfg(test)]
        if let Some(manual) = manual {
            let _ = manual.send(ManualRun { events: tx });
            return;
        }
        running.handle = Some(tokio::spawn(agent::run_turn(
            running.model,
            running.effort,
            system,
            history,
            root,
            tx,
        )));
    }

    fn running_model(&self) -> &'static Model {
        self.running.as_ref().map_or(self.model, |r| r.model)
    }

    /// Fold one AgentEvent into the state and tell the clients. None: the run's channel closed
    async fn on_agent(&mut self, event: Option<AgentEvent>) {
        let Some(running) = &mut self.running else {
            return;
        };
        let turn = running.turn;
        let Some(event) = event else {
            // The agent always ends with Done; without it the task died (a panic)
            let error = running
                .error
                .take()
                .unwrap_or_else(|| "the agent stopped unexpectedly".to_string());
            self.end(Outcome::Failed, Some(error));
            return;
        };
        match event {
            AgentEvent::RequestStart => {
                if let Some(max) = self.max_requests
                    && running.requests >= max
                {
                    let error = format!("stopped: reached --max-turns {max}");
                    self.stop(
                        Outcome::Failed,
                        Some(error),
                        "Not run: the turn was stopped",
                    )
                    .await;
                    return;
                }
                running.requests += 1;
                let request = running.requests;
                self.emit(Event::RequestStarted { turn, request });
            }
            AgentEvent::Stream(StreamEvent::TextDelta(text)) => {
                self.emit(Event::TextDelta { text })
            }
            AgentEvent::Stream(StreamEvent::ToolCallStart { name }) => {
                self.emit(Event::ToolCallStarted { name })
            }
            AgentEvent::Stream(StreamEvent::Usage(usage)) => {
                let model = running.model;
                self.add_usage(model, usage, 0);
            }
            // Thinking isn't sent: clients show a timer. Done never reaches here: the agent sends Reply
            AgentEvent::Stream(StreamEvent::ThinkingDelta(_) | StreamEvent::Done(_)) => {}
            AgentEvent::Reply(reply) => {
                let tool_calls = reply
                    .tool_calls()
                    .map(|call| CallInfo {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                        title: tools::describe(call),
                    })
                    .collect();
                for call in reply.tool_calls() {
                    running.unfinished.push(call.id.clone());
                    running.calls.insert(call.id.clone(), call.clone());
                }
                let event = Event::Reply {
                    text: reply.text(),
                    stop: stop_name(&reply.stop).to_string(),
                    tool_calls,
                };
                // The history keeps the full reply (including thinking); the next request must send it back unchanged
                self.history.push(Message::Assistant(reply));
                self.emit(event);
            }
            AgentEvent::Approve {
                call,
                reason,
                reply,
            } => self.approve(call, reason, reply),
            AgentEvent::WebRequest => {
                let model = running.model;
                self.add_usage(model, Usage::default(), 1);
            }
            AgentEvent::ToolResult(mut result) => {
                if let Some(reason) = running.denied.get(&result.call_id) {
                    result.content = denial_message(reason);
                }
                running.unfinished.retain(|id| *id != result.call_id);
                let call = running.calls.get(&result.call_id);
                let event = Event::ToolResult {
                    call_id: result.call_id.clone(),
                    is_error: result.is_error,
                    summary: call.map(|call| tools::summarize(call, &result)),
                    detail: call.and_then(|call| tools::detail(call, &result)),
                };
                self.history.push(Message::ToolResult(result));
                self.emit(event);
            }
            AgentEvent::Error(error) => running.error = Some(error),
            AgentEvent::Done => self.run_done(),
        }
    }

    /// An agent run finished: end the turn, or (deny-continue) give the model another run to adapt
    fn run_done(&mut self) {
        let Some(running) = &mut self.running else {
            return;
        };
        if let Some(error) = running.error.take() {
            return self.end(Outcome::Failed, Some(error));
        }
        if !running.denied_this_run {
            return self.end(Outcome::Completed, None);
        }
        if running.denials >= MAX_DENIALS {
            let error = format!(
                "stopped after {} denied actions (use --allow-risky to run them)",
                running.denials
            );
            return self.end(Outcome::Failed, Some(error));
        }
        // The run ended on a denial, so the model gets another request with the results
        running.handle = None;
        self.start_run();
    }

    /// A call needs approval. Ask the clients, or let the policy decide at once
    fn approve(&mut self, call: ToolCall, reason: &'static str, reply: oneshot::Sender<bool>) {
        self.next_approval += 1;
        let approval_id = self.next_approval;
        self.emit(Event::ApprovalRequested {
            approval_id,
            call_id: call.id.clone(),
            title: tools::describe(&call),
            reason: reason.to_string(),
            preview: tools::preview(&call),
        });
        let Some(running) = &mut self.running else {
            return;
        };
        let allowed = match self.approval {
            ApprovalPolicy::Ask => {
                running.approval = Some(PendingApproval {
                    id: approval_id,
                    call_id: call.id,
                    reply,
                });
                return;
            }
            ApprovalPolicy::Allow => true,
            ApprovalPolicy::DenyContinue => {
                running.denied.insert(call.id.clone(), reason);
                running.denied_this_run = true;
                running.denials += 1;
                false
            }
        };
        // If the agent has already gone, nobody needs the answer
        let _ = reply.send(allowed);
        self.emit(Event::ApprovalResolved {
            approval_id,
            call_id: call.id,
            allowed,
            by: AnsweredBy::Policy,
        });
    }

    /// approval.answer from a client
    fn answer(&mut self, approval_id: u64, allow: bool) -> CommandResult {
        let pending = self
            .running
            .as_mut()
            .and_then(|running| running.approval.take_if(|a| a.id == approval_id));
        let Some(pending) = pending else {
            return Err(CommandError::new(
                ErrorCode::Stale,
                "this approval was already answered",
            ));
        };
        // If the agent is already gone (it ended with an error), sending fails; ignore it
        let _ = pending.reply.send(allow);
        self.emit(Event::ApprovalResolved {
            approval_id,
            call_id: pending.call_id,
            allowed: allow,
            by: AnsweredBy::Client,
        });
        Ok(Response::Empty {})
    }

    /// Stop the running turn early: abort the agent, give unfinished calls a result so the next request is
    /// valid, and end the turn. A no-op when idle
    async fn stop(&mut self, outcome: Outcome, error: Option<String>, unfinished: &str) {
        let Some(running) = &mut self.running else {
            return;
        };
        // abort makes the agent task stop at its next await. Everything it holds gets dropped: the network reply
        // being read, a running bash process (kill_on_drop). Wait for that, so a caller about to exit doesn't
        // leave a child behind
        if let Some(handle) = running.handle.take() {
            handle.abort();
            let _ = handle.await;
        }
        let Some(running) = &mut self.running else {
            return;
        };
        for call_id in std::mem::take(&mut running.unfinished) {
            self.history.push(Message::ToolResult(ToolResult {
                call_id,
                content: unfinished.to_string(),
                is_error: true,
                images: Vec::new(),
            }));
        }
        self.end(outcome, error);
    }

    fn end(&mut self, outcome: Outcome, error: Option<String>) {
        let Some(running) = self.running.take() else {
            return;
        };
        self.emit(Event::TurnEnded {
            turn: running.turn,
            outcome,
            error,
        });
    }

    fn set_model(&mut self, name: &str, effort: Option<&str>, save: bool) -> CommandResult {
        if self.running.is_some() {
            return Err(CommandError::busy());
        }
        let Some(model) = self.registry.find(name) else {
            return Err(CommandError::new(
                ErrorCode::UnknownModel,
                format!("No model named `{name}`"),
            ));
        };
        let level = match effort {
            None => None,
            Some(_) if model.efforts.is_empty() => {
                return Err(CommandError::new(
                    ErrorCode::BadEffort,
                    format!("{} has no effort setting", model.id),
                ));
            }
            Some(effort) => match model.efforts.iter().find(|&&level| level == effort) {
                Some(&level) => Some(level),
                None => {
                    return Err(CommandError::new(
                        ErrorCode::BadEffort,
                        format!("Unknown effort. Choose {}", model.efforts.join(", ")),
                    ));
                }
            },
        };
        self.model = model;
        if let Some(level) = level {
            self.set_effort(level);
        }
        // A failure only costs the next start its default; the switch stands
        let save_error = save
            .then(|| self.registry.save_choice(model, self.effort_for(model)))
            .and_then(Result::err)
            .map(|e| e.to_string());
        let info = self.model_info(model);
        self.emit(Event::ModelChanged {
            model: info.clone(),
        });
        Ok(Response::ModelSet(ModelSet {
            model: info,
            key: key_status(model),
            save_error,
        }))
    }

    fn effort_for(&self, model: &Model) -> Option<&'static str> {
        self.efforts
            .get(&(model.provider.as_str(), model.id.as_str()))
            .copied()
            .or(model.effort)
    }

    fn set_effort(&mut self, level: &'static str) {
        self.efforts
            .insert((&self.model.provider, &self.model.id), level);
    }

    fn model_info(&self, model: &Model) -> ModelInfo {
        ModelInfo {
            provider: model.provider.clone(),
            id: model.id.clone(),
            effort: self.effort_for(model).map(str::to_string),
            efforts: model
                .efforts
                .iter()
                .map(|level| level.to_string())
                .collect(),
            vision: model.vision,
        }
    }

    /// Count a usage delta for the model that served it, and tell the clients
    fn add_usage(&mut self, model: &'static Model, delta: Usage, web_requests: u64) {
        if delta.is_empty() && web_requests == 0 {
            return;
        }
        self.web_requests += web_requests;
        if !delta.is_empty() {
            match self
                .usage
                .iter_mut()
                .find(|(existing, _)| std::ptr::eq(*existing, model))
            {
                Some((_, usage)) => usage.add(delta),
                None => self.usage.push((model, delta)),
            }
        }
        self.emit(Event::Usage {
            model: model.name(),
            id: model.id.clone(),
            usage: delta,
            web_requests,
            price: model.price,
        });
    }

    fn emit(&self, event: Event) {
        // The client may be gone; the session keeps going until its inbox closes
        let _ = self.events.send(event);
    }
}

/// The next event of the running agent; never resolves when idle
async fn next_agent_event(running: &mut Option<Running>) -> Option<AgentEvent> {
    match running {
        Some(running) => running.events.recv().await,
        None => std::future::pending().await,
    }
}

fn has_image(message: &Message) -> bool {
    matches!(message, Message::User(content)
        if content.iter().any(|part| matches!(part, UserContent::Image { .. })))
}

/// The text of a user message shown on screen: the original text followed by a label per image
fn shown_text(text: &str, images: &[ImageIn]) -> String {
    let mut shown = text.to_string();
    for image in images {
        if !shown.is_empty() {
            shown.push(' ');
        }
        shown.push_str(&crate::attachment::label(image.width, image.height));
    }
    shown
}

/// Whether a model has a key. key_source looks at the config and env vars only; whether ant login works isn't
/// known until a request tries it
fn key_status(model: &Model) -> KeyStatus {
    match model.key_source() {
        Some(_) => KeyStatus::Found,
        None if model.can_use_ant() => KeyStatus::AntLogin,
        None => KeyStatus::Missing,
    }
}

fn mcp_notice(notice: crate::mcp::Notice) -> Event {
    let (level, text) = match notice {
        crate::mcp::Notice::Connected { server, tools } => {
            let noun = if tools == 1 { "tool" } else { "tools" };
            (
                Level::Info,
                format!("MCP {server} connected · {tools} {noun}"),
            )
        }
        crate::mcp::Notice::Failed { server, reason } => (
            Level::Error,
            format!("MCP {server} failed: {reason} (see /mcp)"),
        ),
    };
    Event::Notice {
        level,
        show: Show::Toast,
        text,
    }
}

/// What the model is told instead of "The user denied this action" under deny-continue: nobody can approve
/// anything in this run, so asking again won't help, but another way of doing it might
fn denial_message(reason: &str) -> String {
    format!(
        "Denied: capy is running non-interactively (capy -p) and this action needs approval ({reason}). \
         Nobody can approve it in this run. Do the task another way if you can; otherwise finish and \
         tell the user which command or change they need to run themselves."
    )
}

// ---------------------------------------------------------------------------------------------------------------
// Test hooks: look inside, or drive a turn by hand

#[cfg(test)]
pub enum TestOp {
    /// Start a turn without a user message whose agent events come from the returned sender
    StartTurn(oneshot::Sender<mpsc::UnboundedSender<AgentEvent>>),
    PushHistory(Message),
    History(oneshot::Sender<Vec<Message>>),
    /// The system prompt for the current model
    System(oneshot::Sender<String>),
    Usage(oneshot::Sender<(Vec<UsageRow>, u64)>),
    State(oneshot::Sender<State>),
}

#[cfg(test)]
impl Session {
    fn on_test(&mut self, op: TestOp) {
        match op {
            TestOp::StartTurn(reply) => {
                self.begin_turn();
                let (tx, events) = mpsc::unbounded_channel();
                if let Some(running) = &mut self.running {
                    running.events = events;
                }
                let _ = reply.send(tx);
            }
            TestOp::PushHistory(message) => self.history.push(message),
            TestOp::History(reply) => {
                let _ = reply.send(self.history.clone());
            }
            TestOp::System(reply) => {
                let _ = reply.send(self.prompt.render(self.model));
            }
            TestOp::Usage(reply) => {
                let _ = reply.send((self.usage_rows(), self.web_requests));
            }
            TestOp::State(reply) => {
                let _ = reply.send(self.state());
            }
        }
    }
}

#[cfg(test)]
impl Client {
    fn test_op<T>(&self, op: impl FnOnce(oneshot::Sender<T>) -> TestOp) -> T {
        let (reply, answer) = oneshot::channel();
        self.send(Inbox::Test(op(reply))).unwrap();
        answer.blocking_recv().unwrap()
    }

    /// Wait until the session has handled everything sent to it so far, agent events included
    pub fn sync(&self) {
        self.blocking(Command::Ping).unwrap();
    }

    pub fn start_test_turn(&self) -> mpsc::UnboundedSender<AgentEvent> {
        self.test_op(TestOp::StartTurn)
    }

    pub fn push_history(&self, message: Message) {
        self.send(Inbox::Test(TestOp::PushHistory(message)))
            .unwrap();
        self.sync();
    }

    pub fn history(&self) -> Vec<Message> {
        self.test_op(TestOp::History)
    }

    pub fn system_prompt(&self) -> String {
        self.test_op(TestOp::System)
    }

    pub fn usage(&self) -> (Vec<UsageRow>, u64) {
        self.test_op(TestOp::Usage)
    }

    pub fn state(&self) -> State {
        self.test_op(TestOp::State)
    }

    /// Every event queued so far
    pub fn drain(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            events.push(event);
        }
        events
    }
}

#[cfg(test)]
mod tests;
