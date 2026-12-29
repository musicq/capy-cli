//! The engine: one conversation's state and its turn loop, independent of how it's shown.
//!
//! A [`Session`] owns what the TUI used to own for the conversation: the history sent to the model, the frozen
//! prompt snapshot and skill catalog, the model and per-model efforts, usage totals, the running turn and a
//! pending approval. Front ends talk to it only through a [`crate::client::Client`]: they send [`Command`]s and read
//! [`Event`]s, both serde types of the daemon protocol (docs/design/daemon.md, section 4.4). A connection task
//! (daemon/conn.rs) sits between the two and holds a [`Handle`], whether the client is in this process or on a socket.
//!
//! Any number of clients attach to one session ([`Handle::attach`]). Each gets the snapshot, the durable events it
//! hasn't seen, the turn in progress and then live events from its own queue, all taken at one moment, so nothing is
//! missed or doubled. The session never waits for a client: one whose bounded queue is full is dropped, and resumes
//! later from the last seq it saw.
//!
//! The session runs as a tokio task. A turn is one or more runs of the agent loop (agent::run_turn): the agent
//! reports what happens through AgentEvents, and the session folds them into the history and turns them into
//! Events with the display text (tools::describe and friends) already filled in, so clients never call the tools.
//!
//! Approvals are state, not a question a client must answer: the session announces one with
//! `approval_requested`, holds the agent's oneshot, and resolves it when any client answers (or the policy does).
//! The headless policies live here too: `deny-continue` (deny what would ask, tell the model why, keep going,
//! give up after [`MAX_DENIALS`]) and `max_requests`.
//!
//! Messages while a turn runs (waiting.rs, docs/design/background-tasks.md): `turn.steer` puts one into the turn before
//! its next model request, `turn.queue` keeps one for after the turn.
//!
//! Commands in the background (tasks.rs, background.rs): the session records when a task starts and ends, tells the
//! model with the next request, and starts a turn for it when nothing else is going on.
//!
//! Sub-agents (subagent.rs, agents.rs): each is a session of its own that this one starts and listens to. To the clients
//! and the model it is a background task with a report.
//!
//! Threads (design section 3): the session journals before it emits. Every durable event is first appended to the
//! thread's journal as a record, and what goes to clients is the projection of the written record (`project.rs`),
//! with the record's `seq`. The thread's directory, journal and lock are created at the first user message, so a
//! session nobody typed into leaves nothing behind. A resumed thread ([`open`]) starts from its journal: the frozen
//! prompt and skills, the history, model, effort and usage, and its records projected again for the client.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::agent::{self, AgentEvent};
use crate::compact::{Trigger, TurnKind};
use crate::llm::{
    CompactionConfig, Message, Model, Price, Registry, RetryInfo, StopReason, StreamEvent,
    ToolCall, ToolResult, Until, Usage, UserContent,
};
use crate::prompt::SessionPrompt;
use crate::sandbox::{Facts, Info, Opening, Sandbox, Until as OpenUntil, What};
use crate::skills::{self, SkillCatalog, SkillSource};
use crate::subagent::{Limits, Role, Step};
use crate::tasks::{Change, StoppedBy, TaskInfo};
use crate::thread::{
    self, ApprovalBy, Journal, Opened, Record, RecordBody, Synthetic, ThreadId, ThreadLock,
    ThreadMeta, ThreadStarted, ThreadStore, TurnOutcome,
    journal::{Changes, Did, StoredToolResult, Undone},
};
use crate::tools;
use crate::undo::recorder::{News, Recorder, Records, Steps};
use access::Access;
use agents::Child;
use background::Background;
pub use changes::AFTER;
use changes::Work;
use commands::Commands;
pub use commands::{MAX_OUTPUT_CHARS, UserCommand};
use compaction::{Auto, Compacting, Gauge};
pub use diff::Diff;
pub use handover::{Announce, Carry, Freeze};
pub use project::Projector;
pub use undo::{How, STILL_WORKING, UndoPreview};
use waiting::Waiting;
pub use waiting::{WaitMode, WaitingMessage};

mod access;
mod agents;
mod background;
mod changes;
mod commands;
mod compaction;
mod diff;
mod handover;
mod project;
mod undo;
mod waiting;

/// Under `deny-continue`, after this many denied actions the model is clearly stuck on something it can't do
/// here; stop paying for it
pub const MAX_DENIALS: u32 = 8;

// ---------------------------------------------------------------------------------------------------------------
// Requests

/// What a client asks the session to do. Serialized as `{"method": "turn.send", "params": {…}}`; the request id of
/// the wire format belongs to the transport (proto.rs), which pairs each command with its reply
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params")]
pub enum Command {
    /// Start a turn with a user message. Errors: `busy`, `no_vision`, `skill_failed`, `upgrading`
    #[serde(rename = "turn.send")]
    TurnSend(TurnSend),
    /// A message for the running turn: the model gets it with its next request, after the tool results so far. If the
    /// turn ends first, it starts the next one. Idle: the same as `turn.send`. `approval` and `max_requests` only count
    /// then. Errors: `no_vision`, `skill_failed`, `upgrading`
    #[serde(rename = "turn.steer")]
    TurnSteer(TurnSend),
    /// A message for after the running turn. They are sent in order, each once the reply to the one before has ended.
    /// Idle: the same as `turn.send`. Errors as for `turn.steer`
    #[serde(rename = "turn.queue")]
    TurnQueue(TurnSend),
    /// Replace the conversation by a summary to free up context. It is a turn without a user message. `focus`: what the
    /// summary should pay attention to. Errors: `busy`, `nothing_to_compact`, `upgrading`
    #[serde(rename = "thread.compact")]
    ThreadCompact {
        #[serde(default)]
        focus: Option<String>,
    },
    /// The user ran a command themself, and this is what came of it. The client ran it: this process runs nothing for
    /// it. The model hears of it with its next request. Works during a turn. Error: `too_large`
    #[serde(rename = "thread.command")]
    UserRan(UserCommand),
    /// The messages that weren't sent yet
    #[serde(rename = "queue.list")]
    QueueList,
    /// Take a waiting message back, with its images. Error `stale` when it was sent already. Taking the same one again
    /// gives the same answer, so nothing is lost when the reply doesn't arrive
    #[serde(rename = "queue.take")]
    QueueTake { id: u64 },
    /// The background tasks: those that run and the last ones that ended
    #[serde(rename = "task.list")]
    TaskList,
    /// A task and the end of what it printed. Error `stale` when there is no such task
    #[serde(rename = "task.output")]
    TaskOutput { id: u64 },
    /// Stop a task and everything it started. It is answered at once with the task as it is; `task_ended` follows when
    /// it is gone. A no-op when it is over. Error `stale` when there is no such task
    #[serde(rename = "task.stop")]
    TaskStop { id: u64 },
    /// Stop the running turn, with the command it waits for. Background tasks go on. A no-op when idle. Messages that wait are held then: they are only sent when a client
    /// takes them back and sends them again
    #[serde(rename = "turn.cancel")]
    TurnCancel,
    /// Answer the pending approval. Error `stale` if it was already answered or the turn ended
    #[serde(rename = "approval.answer")]
    ApprovalAnswer {
        approval_id: u64,
        allow: bool,
        /// How long to open what was asked for. None, from an older client: until the reply ends
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<OpenUntil>,
    },
    /// Open something for commands and file tools: a path, a group or `$NAME`. Works during a turn. Error `unsure`: ask
    /// the user once more, and send it with `sure`
    #[serde(rename = "access.allow")]
    AccessAllow {
        what: String,
        #[serde(default)]
        write: bool,
        until: OpenUntil,
        #[serde(default)]
        sure: bool,
    },
    /// Close something again, as it is named in the snapshot's `sandbox.open`. Error `stale`: it isn't open
    #[serde(rename = "access.close")]
    AccessClose { what: String, until: OpenUntil },
    /// What is open
    #[serde(rename = "sandbox.get")]
    SandboxGet,
    /// Switch it on or off in this thread
    #[serde(rename = "sandbox.set")]
    SandboxSet { on: bool },
    /// Switch model and/or effort. `effort: None` keeps the model's current effort. With `save`, also remember the
    /// choice in config.toml for the next start. Errors: `busy`, `unknown_model`, `bad_effort`
    #[serde(rename = "thread.set_model")]
    SetModel {
        model: String,
        #[serde(default)]
        effort: Option<String>,
        #[serde(default)]
        save: bool,
    },
    /// The rows of the model page
    #[serde(rename = "models.list")]
    ModelsList,
    /// Markdown for `/config`, `/skills`, `/mcp`: the session's view is the one in effect
    #[serde(rename = "info.get")]
    InfoGet { topic: Topic },
    /// Version, pid, state, attached clients, MCP servers
    #[serde(rename = "daemon.status")]
    DaemonStatus,
    /// Replace the daemon by this executable the next time the thread is idle. An older version only with
    /// `allow_downgrade`. The daemon answers it (daemon/upgrade.rs); a session without one can't
    #[serde(rename = "daemon.upgrade")]
    DaemonUpgrade {
        exe: String,
        #[serde(default)]
        allow_downgrade: bool,
    },
    /// End the process that hosts the thread. Error `busy` while a turn or a background task runs, unless `force`: then
    /// they are stopped first
    #[serde(rename = "daemon.shutdown")]
    DaemonShutdown {
        #[serde(default)]
        force: bool,
    },
    /// What taking back this turn and everything after it would do. Without `turn`: the last one with a message of the
    /// user's. Errors: `busy`, `nothing_to_undo`
    #[serde(rename = "undo.preview")]
    UndoPreview {
        #[serde(default)]
        turn: Option<u64>,
    },
    /// Do it. `token` is the preview's. Answered with the message, for the input box. Error `stale` when the answer to
    /// `undo.preview` is another one now: ask again. The same token again gives the same answer
    #[serde(rename = "undo.apply")]
    UndoApply { turn: u64, token: String },
    /// Put back what the last undo took. `undone`: the seq of its event, so that the same request again does nothing.
    /// Errors: `busy`, `nothing_to_undo`, `stale` when something was said since
    #[serde(rename = "undo.redo")]
    UndoRedo {
        #[serde(default)]
        undone: Option<u64>,
    },
    /// What changed in the files since before the last turn that changed something, as they are now. `all`: since the
    /// start of the thread. Works during a turn
    #[serde(rename = "diff.get")]
    DiffGet {
        #[serde(default)]
        all: bool,
    },
    #[serde(rename = "ping")]
    Ping,
}

/// Every method of [`Command`]: anything else is answered with `unknown_method`
pub const METHODS: &[&str] = &[
    "turn.send",
    "turn.steer",
    "turn.queue",
    "thread.compact",
    "thread.command",
    "queue.list",
    "queue.take",
    "task.list",
    "task.output",
    "task.stop",
    "turn.cancel",
    "approval.answer",
    "access.allow",
    "access.close",
    "sandbox.get",
    "sandbox.set",
    "thread.set_model",
    "models.list",
    "info.get",
    "daemon.status",
    "daemon.upgrade",
    "daemon.shutdown",
    "undo.preview",
    "undo.apply",
    "undo.redo",
    "diff.get",
    "ping",
];

impl Command {
    /// A command from its wire form. A method this capy doesn't know and params that don't fit are errors for the
    /// client, not for the connection
    pub fn parse(method: &str, params: serde_json::Value) -> Result<Self, CommandError> {
        if !METHODS.contains(&method) {
            return Err(CommandError::new(
                ErrorCode::UnknownMethod,
                format!(
                    "this capy ({}) has no method `{method}`",
                    crate::proto::VERSION
                ),
            ));
        }
        let params = match params {
            serde_json::Value::Null => serde_json::json!({}),
            params => params,
        };
        let parse = |value| serde_json::from_value::<Self>(value);
        parse(serde_json::json!({"method": method, "params": params}))
            // Methods without params are unit variants, which refuse even an empty object
            .or_else(|e| parse(serde_json::json!({"method": method})).map_err(|_| e))
            .map_err(|e| CommandError::new(ErrorCode::InvalidParams, format!("{method}: {e}")))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnSend {
    /// Lets a client re-send after a reconnect without sending twice: a message with an id the thread already has
    /// is answered with that message's turn
    #[serde(default)]
    pub client_msg_id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub images: Vec<ImageIn>,
    /// Expand a `/skill args` message into the skill's instructions. `capy -p` sends its prompt as is
    #[serde(default = "yes")]
    pub expand_skills: bool,
    /// How this turn's approvals are decided, when not by the session's own policy: `capy -p` can't answer any,
    /// also on a thread whose daemon a TUI started
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<ApprovalPolicy>,
    /// This turn's limit on model requests (`capy -p --max-turns`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_requests: Option<u32>,
    /// Open until this turn ends: `capy -p --allow`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open: Vec<Opening>,
    /// No sandbox for this turn
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_sandbox: bool,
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
            approval: None,
            max_requests: None,
            open: Vec::new(),
            no_sandbox: false,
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
    /// Before `Turn`, which matches this too
    Undo(Box<UndoPreview>),
    Turn {
        turn: u64,
    },
    /// The message waits, under this id
    Waiting {
        waiting: u64,
    },
    Queue {
        messages: Vec<WaitingMessage>,
    },
    /// A message that was taken back, as it was sent
    Taken {
        text: String,
        images: Vec<ImageIn>,
    },
    Tasks {
        tasks: Vec<TaskInfo>,
    },
    /// Before `Task`, which matches this too
    TaskOutput {
        task: TaskInfo,
        output: String,
        /// What a sub-agent did. `output` says the same as text
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        steps: Vec<Step>,
    },
    Task {
        task: TaskInfo,
    },
    ModelSet(ModelSet),
    Models {
        models: Vec<ModelRow>,
    },
    Info {
        markdown: String,
    },
    Status(HostStatus),
    Sandbox {
        sandbox: Info,
        /// What `access.allow` opened, as people write it
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opened: Option<Opening>,
        /// How many MCP servers there are: the sandbox doesn't hold them
        #[serde(default)]
        mcp: usize,
    },
    Diff {
        diff: Box<Diff>,
    },
    /// `daemon.upgrade` was accepted; it happens once the thread is idle
    Scheduled {
        scheduled: bool,
    },
    /// Last: it matches any object
    Empty {},
}

/// The reply to `daemon.status`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostStatus {
    pub version: String,
    pub pid: u32,
    pub uptime_ms: u64,
    pub state: State,
    /// Attached clients, the asking one included
    pub clients: usize,
    /// Background tasks that run
    #[serde(default)]
    pub tasks: usize,
    pub mcp: Vec<McpServer>,
    /// The version (or the executable) the daemon switches to once the thread is idle
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServer {
    pub name: String,
    /// `disabled`, `connecting`, `connected` or `failed`
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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
    /// There is too little in the thread for `thread.compact`
    NothingToCompact,
    /// There is nothing to take back or to put back
    NothingToUndo,
    /// The daemon is being replaced by another version right now. Nothing was done; it can be sent again after
    /// reconnecting (client.rs does)
    Upgrading,
    /// The daemon is older than the client and doesn't have this method
    UnknownMethod,
    InvalidParams,
    /// It would open more than the user may have meant. Ask, then send it with `sure`
    Unsure,
    /// The request is over the protocol's line limit
    TooLarge,
    /// The session or the connection to it is gone
    Closed,
    /// A code from a newer capy; its message still reads
    #[serde(other)]
    Other,
}

impl CommandError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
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
/// Durable events (see [`Event::is_durable`]) are the ones the journal records and an attaching client gets replayed
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum Event {
    /// The thread exists from here on: at the first user message or command, or record 0 of a resumed thread.
    /// `saved`: it is written to disk (false with `[threads] persist = false`, or when it can't be)
    ThreadStarted {
        id: ThreadId,
        saved: bool,
    },
    TurnStarted {
        turn: u64,
        model: String,
        effort: Option<String>,
        /// None: a user's message, or the end of a background task
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<TurnKind>,
    },
    /// The model starts to summarize the conversation. It is over at `compacted`, the next `request_started` or
    /// `turn_ended`
    CompactionStarted {
        trigger: Trigger,
        tokens_before: u64,
    },
    /// The model goes on with a summary instead of the conversation before this. `tokens_after` is an estimate
    Compacted {
        trigger: Trigger,
        #[serde(default)]
        focus: Option<String>,
        summary: String,
        tokens_before: u64,
        tokens_after: u64,
    },
    /// The user message as the screen shows it (images as labels, a skill invocation as typed).
    /// Clients draw it when this arrives, so every client shows the same order
    UserMessage {
        turn: u64,
        shown: String,
        client_msg_id: Option<String>,
        /// It waited under this id (`turn.steer`, `turn.queue`)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        waiting: Option<u64>,
        /// Not from the user: capy tells the model how these background tasks ended
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tasks: Vec<u64>,
        /// Nor this: capy tells the model of these commands. Clients have them from `user_command`
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        commands: Vec<String>,
        /// Not from the user either: capy tells the model what they opened
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        from_capy: bool,
        /// Only for clients that don't know `turns_undone`, which follows
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        note: bool,
    },
    /// The user ran this command themself, with `!`
    UserCommand(UserCommand),
    /// This turn and what came after it don't count any more: the user took them back
    TurnsUndone {
        turn: u64,
        /// The beginning of the message
        shown: String,
        #[serde(flatten)]
        did: Did,
    },
    /// And put them back. `undone`: the seq of the `turns_undone`
    TurnsRedone {
        undone: u64,
        shown: String,
        #[serde(flatten)]
        did: Did,
    },
    /// A command runs in the background from here on
    TaskStarted {
        task: TaskInfo,
    },
    /// It finished, was stopped, or was lost in a crash
    TaskEnded {
        task: TaskInfo,
    },
    /// A sub-agent does something else now, or used more. At most one a second for each
    TaskProgress {
        task: TaskInfo,
    },
    /// The messages that wait changed: all of them, in the order they will be sent
    QueueChanged {
        messages: Vec<WaitingMessage>,
    },
    /// A model request starts. `request` counts from 1 within the turn
    RequestStarted {
        turn: u64,
        request: u32,
    },
    /// The request failed before anything of the reply arrived, and is sent again after a wait: `request_started`
    /// follows then, except in a compaction. None: a reply comes in now, or nobody waits any more
    Retry {
        #[serde(default)]
        retry: Option<RetryInfo>,
    },
    /// The model started to think in this request. Once per request; the thinking itself stays in the session
    ThinkingStarted,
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
    /// A tool runs from here on, until its `tool_result`
    ToolStarted {
        call_id: String,
    },
    ApprovalRequested(ApprovalInfo),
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
        /// What the sandbox kept from it
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        closed: Vec<Refused>,
    },
    /// A usage delta for one model (totals are in the snapshot). A billed web call is `web_requests: 1`
    Usage {
        /// provider/id
        model: String,
        id: String,
        usage: Usage,
        web_requests: u64,
        price: Price,
        /// A sub-agent made it
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<u64>,
    },
    TurnEnded {
        turn: u64,
        outcome: Outcome,
        error: Option<String>,
        /// When the error is one that `error` explains by itself
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<EndReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changes: Option<Box<Changes>>,
    },
    ModelChanged {
        model: ModelInfo,
    },
    /// Something was opened or closed, or the sandbox switched
    SandboxChanged {
        sandbox: Info,
    },
    /// How full the model's context window is. After each reply, tool result, compaction and model switch
    Context(ContextInfo),
    Notice {
        level: Level,
        show: Show,
        text: String,
    },
    /// The replay after attaching is over; live events follow. `turn` is the turn in progress, if there is one
    Synced {
        turn: Option<Box<InProgress>>,
    },
    /// The last event before the daemon closes the connection. With `reconnect` the client should come back
    Closing {
        reason: ClosingReason,
        reconnect: bool,
    },
}

/// The part of a running turn that no durable event has yet
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InProgress {
    pub turn: u64,
    /// The model request being streamed; None between requests (a tool runs, or an approval is pending)
    pub request: Option<u32>,
    /// How long ago that request started
    pub elapsed_ms: u64,
    /// Its reply text so far
    pub partial_text: String,
    /// The names of the tool calls it has started
    pub started_tools: Vec<String>,
    /// The model has thought in it (`thinking_started`)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub thinking: bool,
    pub pending_approval: Option<ApprovalInfo>,
    /// The tool that runs now
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<RunningTool>,
    /// The conversation is being summarized
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compacting: Option<CompactingInfo>,
    /// The last request failed. `wait_ms` is what is left of the wait
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactingInfo {
    pub trigger: Trigger,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningTool {
    pub call_id: String,
    pub elapsed_ms: u64,
}

/// A pending approval: the data of its `approval_requested`
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ApprovalInfo {
    pub approval_id: u64,
    pub call_id: String,
    pub title: String,
    pub reason: String,
    pub preview: String,
    /// What is open to the command besides if the user agrees
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opens: Vec<String>,
    /// It is a request to open something, not to run something. The answer may have a `scope`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<AccessAsk>,
}

/// What the model wants the user to open
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessAsk {
    /// As people write it
    pub what: String,
    #[serde(default)]
    pub write: bool,
    /// The model's words, on one line
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What it opens just now, where the name doesn't say it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opens: Option<String>,
    /// It can be opened for the project: there is one
    #[serde(default)]
    pub project: bool,
}

/// What the next request takes of the model's context window
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextInfo {
    pub used: u64,
    /// The provider hasn't counted it yet, or the last count is another model's
    pub estimated: bool,
    /// None: nobody said how large it is
    #[serde(default)]
    pub window: Option<u64>,
    /// The percentage at which capy compacts by itself, rounded down. None: it doesn't
    #[serde(default)]
    pub at: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosingReason {
    /// Nobody was attached for the linger time
    Idle,
    /// SIGTERM or `daemon.shutdown`
    Shutdown,
    /// This client read too slowly
    Lagged,
    /// The daemon becomes another version. It answers on the same socket again in a moment
    Upgrade,
    /// A reason from a newer capy
    #[serde(other)]
    Other,
}

impl Event {
    /// Whether the journal records this event (section 3.2); the others are live-only
    pub fn is_durable(&self) -> bool {
        matches!(
            self,
            Event::ThreadStarted { .. }
                | Event::TurnStarted { .. }
                | Event::TaskStarted { .. }
                | Event::TaskEnded { .. }
                | Event::UserMessage { .. }
                | Event::UserCommand(_)
                | Event::Compacted { .. }
                | Event::Reply { .. }
                | Event::ApprovalResolved { .. }
                | Event::ToolResult { .. }
                | Event::Usage { .. }
                | Event::TurnEnded { .. }
                | Event::TurnsUndone { .. }
                | Event::TurnsRedone { .. }
                | Event::ModelChanged { .. }
        )
    }
}

/// An event as it goes to a client: `{"event": "tool_result", "seq": 41, "data": {…}}`. `seq` is the journal
/// record's, on durable events of a thread that has one (section 4.4)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(flatten)]
    pub event: Event,
}

/// Something a call wanted and didn't get
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Refused {
    /// A path, a group or `$NAME`, as people write it
    pub what: String,
    #[serde(default)]
    pub write: bool,
    /// Why the user can't open it either
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub never: Option<String>,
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

/// Why a turn failed, where that isn't just a failed request
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// The conversation doesn't fit the model's context window
    ContextFull,
    /// The provider was busy, had an error or wasn't reachable, and trying again didn't help
    Unavailable,
    /// One from a newer capy
    #[serde(other)]
    Other,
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

/// A model as clients show it: the label, the model and effort pages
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

/// Paths go to clients as text for display and grouping. One that isn't UTF-8 must not fail the whole snapshot
fn lossy_path<S: serde::Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&path.to_string_lossy())
}

/// What a client needs to draw the thread before any event: the `thread` object of the handshake (section 4.5)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    /// None until the first user message creates the thread
    pub thread_id: Option<ThreadId>,
    /// The seq of the last record the snapshot includes: replayed events up to it are already counted in `usage`,
    /// `web_requests` and `model` (only their display is still to do)
    pub last_seq: Option<u64>,
    #[serde(serialize_with = "lossy_path")]
    pub workspace_root: PathBuf,
    /// Git top level or the workspace root: groups input history and, later, threads
    #[serde(serialize_with = "lossy_path")]
    pub project_dir: PathBuf,
    pub state: State,
    pub model: ModelInfo,
    pub usage: Vec<UsageRow>,
    /// The part of `usage` that sub-agents took
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents_usage: Vec<UsageRow>,
    pub web_requests: u64,
    pub skills: Vec<SkillInfo>,
    /// Shown once at the top of the message area
    pub warnings: Vec<String>,
    /// Messages that weren't sent yet; `queue_changed` replaces them
    #[serde(default)]
    pub queue: Vec<WaitingMessage>,
    /// As `task.list`
    #[serde(default)]
    pub tasks: Vec<TaskInfo>,
    /// None while there is no message, and from an older capy
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextInfo>,
    /// None: from a capy without one
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Info>,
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

/// The stop reason's wire name (the journal has its own copy, which the projection uses)
#[cfg(test)]
pub fn stop_name(stop: &StopReason) -> &str {
    match stop {
        StopReason::EndTurn => "end_turn",
        StopReason::ToolUse => "tool_use",
        StopReason::MaxTokens => "max_tokens",
        StopReason::Refusal => "refusal",
        StopReason::ContextFull => crate::llm::CONTEXT_FULL,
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
        crate::llm::CONTEXT_FULL => StopReason::ContextFull,
        other => StopReason::Other(other.to_string()),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The handle: how the host and the connection tasks reach the session

/// What goes into the session's inbox
enum Inbox {
    Request {
        command: Command,
        reply: oneshot::Sender<CommandResult>,
    },
    Attach {
        attach: Attach,
        reply: oneshot::Sender<Attached>,
    },
    /// A client is gone (its connection ended)
    Detach(u64),
    /// MCP servers connecting in the background (process-wide, started by the host)
    Mcp(crate::mcp::Notice),
    /// Nobody who could answer was attached for the whole wait: deny this approval, if that is still so
    ExpireApproval { id: u64, waited: Duration },
    /// Hold still for a daemon upgrade, if the thread can be handed over now
    Freeze(oneshot::Sender<Freeze>),
    /// The upgrade didn't happen after all: go on, and tell the clients that come back
    Thaw(Option<Announce>),
    /// Something the host has to say
    Notice { level: Level, text: String },
    /// End the session if it is still idle with no client attached; says whether it did
    CloseIfUnattended(oneshot::Sender<bool>),
    /// End the session: stop a running turn, flush the journal, release the thread's lock, then reply
    Close {
        end: End,
        reply: oneshot::Sender<()>,
    },
    #[cfg(test)]
    Test(TestOp),
}

/// Why a session is told to end, which is how a running turn is recorded
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The user quit: a running turn is cancelled
    Cancelled,
    /// The host has to stop (SIGTERM): a running turn is interrupted, as after a crash
    Interrupted,
}

/// How a client attaches
#[derive(Debug, Clone, PartialEq)]
pub struct Attach {
    /// Replay only durable events after this seq (a client that reconnects); None: all of them
    pub resume_after: Option<u64>,
    /// False: no replay at all
    pub replay: bool,
    /// The client can answer approvals
    pub approvals: bool,
    /// How many events may wait for this client before it is dropped
    pub queue: usize,
}

/// What an attached client gets, all from one moment: the snapshot, the events up to it, the turn in progress, and a
/// queue that starts with the next event. Dropping it detaches the client.
///
/// The queue ending without a `closing` event means the client was dropped for being too slow
pub struct Attached {
    pub snapshot: Snapshot,
    pub replay: Vec<Arc<Envelope>>,
    pub synced: Event,
    pub events: mpsc::Receiver<Arc<Envelope>>,
    id: u64,
    inbox: mpsc::UnboundedSender<Inbox>,
}

impl Drop for Attached {
    fn drop(&mut self) {
        let _ = self.inbox.send(Inbox::Detach(self.id));
    }
}

/// What the host watches to decide how long to stay
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    /// Attached clients, and how many of them can answer approvals
    pub clients: usize,
    pub approvers: usize,
    /// The pending approval's id
    pub approval: Option<u64>,
    /// The thread is on disk, so it can be resumed after this process ends
    pub saved: bool,
    /// Background tasks that run, or whose end the model is about to be told
    pub tasks: usize,
    /// The model has no key. This process won't find one: it keeps the variables and the config that it started with
    pub no_key: bool,
    /// Counts attaches, detaches and finished turns, so two of them in a row are seen even when nothing else differs
    pub activity: u64,
    /// The session ended in order. Its channel closing without this is a crash
    pub ended: bool,
}

/// The host's end of a session. The session ends when every handle is gone
#[derive(Clone)]
pub struct Handle {
    inbox: mpsc::UnboundedSender<Inbox>,
    status: watch::Receiver<Status>,
}

impl Handle {
    /// Send a command and wait for its reply. Events the session emitted while handling it are already in every
    /// client's queue when this returns
    pub async fn request(&self, command: Command) -> CommandResult {
        let (reply, answer) = oneshot::channel();
        self.send(Inbox::Request { command, reply })?;
        answer.await.unwrap_or_else(|_| Err(closed()))
    }

    /// Attach a client. None when the session has ended
    pub async fn attach(&self, attach: Attach) -> Option<Attached> {
        let (reply, answer) = oneshot::channel();
        self.send(Inbox::Attach { attach, reply }).ok()?;
        answer.await.ok()
    }

    /// End the session and wait until its thread is flushed
    pub async fn close(&self, end: End) {
        let (reply, done) = oneshot::channel();
        if self.send(Inbox::Close { end, reply }).is_ok() {
            let _ = done.await;
        }
    }

    /// The same, for the TUI's loop
    pub fn close_blocking(&self, end: End) {
        let (reply, done) = oneshot::channel();
        if self.send(Inbox::Close { end, reply }).is_ok() {
            let _ = done.blocking_recv();
        }
    }

    /// End the session unless a client came or a turn runs. True when it ended (now or before)
    pub async fn close_if_unattended(&self) -> bool {
        let (reply, answer) = oneshot::channel();
        if self.send(Inbox::CloseIfUnattended(reply)).is_err() {
            return true;
        }
        answer.await.unwrap_or(true)
    }

    pub fn expire_approval(&self, id: u64, waited: Duration) {
        let _ = self.send(Inbox::ExpireApproval { id, waited });
    }

    /// The session's status, and a way to wait for changes
    pub fn status(&self) -> watch::Receiver<Status> {
        self.status.clone()
    }

    /// Wait until the session has ended or crashed
    pub async fn ended(&self) {
        let mut status = self.status();
        // An error is the crash: the session let go of its status without ending in order
        let _ = status.wait_for(|status| status.ended).await;
    }

    /// The session has ended or crashed
    pub fn is_closed(&self) -> bool {
        self.inbox.is_closed()
    }

    fn send(&self, message: Inbox) -> Result<(), CommandError> {
        self.inbox.send(message).map_err(|_| closed())
    }
}

/// MCP notices for whichever session the host runs now. The host starts it once; each session it spawns takes it
/// over, so `/new` and `/resume` keep getting them. It holds no session open
#[derive(Clone)]
pub struct Notices(std::sync::Arc<std::sync::Mutex<Option<mpsc::WeakUnboundedSender<Inbox>>>>);

impl Notices {
    pub fn start(notices: std::sync::mpsc::Receiver<crate::mcp::Notice>) -> Self {
        let current = Self(Default::default());
        let target = current.clone();
        // The MCP channel is a std one: a small thread moves its notices into the current session's inbox
        std::thread::spawn(move || {
            for notice in notices {
                let inbox = target
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .and_then(mpsc::WeakUnboundedSender::upgrade);
                if let Some(inbox) = inbox {
                    let _ = inbox.send(Inbox::Mcp(notice));
                }
            }
        });
        current
    }

    fn attach(&self, inbox: &mpsc::UnboundedSender<Inbox>) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(inbox.downgrade());
    }
}

/// A thread opened by its owner: locked, repaired, and read. Hand it to [`Config::resume`]
pub struct Resume {
    lock: Arc<ThreadLock>,
    opened: Opened,
}

impl Resume {
    pub fn id(&self) -> ThreadId {
        self.lock.id()
    }

    /// The thread's lock, for a host that needs the thread a little longer than the session
    pub fn lock(&self) -> Arc<ThreadLock> {
        self.lock.clone()
    }

    /// `provider/id` of the thread's model, from its last turn or model switch
    pub fn model(&self) -> Option<&str> {
        self.opened.totals.model.as_deref()
    }

    pub fn effort(&self) -> Option<&str> {
        self.opened.totals.effort.as_deref()
    }

    /// The thread's frozen prompt snapshot
    pub fn prompt(&self) -> &SessionPrompt {
        &self.opened.started.prompt
    }
}

/// Open a thread to resume it: take its lock (refused with [`thread::Error::Locked`] while another process holds
/// it), repair it (design 3.5) and read it
pub fn open(store: &ThreadStore, id: ThreadId) -> Result<Resume, thread::Error> {
    open_locked(store, Arc::new(store.lock(id)?))
}

/// The same for a caller that already holds the thread's lock (the daemon)
pub fn open_locked(store: &ThreadStore, lock: Arc<ThreadLock>) -> Result<Resume, thread::Error> {
    let opened = store.open(&lock)?;
    Ok(Resume { lock, opened })
}

pub fn closed() -> CommandError {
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
    /// When the conversation is compacted by itself
    pub compaction: CompactionConfig,
    pub warnings: Vec<String>,
    /// MCP connection notices to pass on as `notice` events
    pub notices: Option<Notices>,
    /// Where a new thread is written. None: nowhere (records still get their seq)
    pub store: Option<ThreadStore>,
    /// A new thread takes its id from this lock and is written under it: the daemon locks its thread before the
    /// session exists. None: the session makes an id, and locks it at the first message
    pub lock: Option<Arc<ThreadLock>>,
    /// Continue this thread instead of starting a new one
    pub resume: Option<Resume>,
    /// What the previous image of this daemon handed over (daemon/upgrade.rs)
    pub carry: Option<Carry>,
    /// On resume, the thread's model and effort win over `model` and `effort` (the TUI). `capy -p` picks its own
    pub thread_model: bool,
    /// What commands and file tools can reach. None by default: hosts call [`Config::sandboxed`]
    pub sandbox: Sandbox,
    /// It is a sub-agent's session
    pub role: Option<Role>,
    /// For the sub-agents it starts
    pub agent_limits: Limits,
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
            compaction: registry.compaction(),
            warnings: Vec::new(),
            notices: None,
            store: None,
            lock: None,
            resume: None,
            carry: None,
            thread_model: true,
            sandbox: Sandbox::none(),
            role: None,
            agent_limits: Limits::default(),
            #[cfg(test)]
            manual: None,
        }
    }

    /// With the sandbox of this thread's folder, from the environment
    pub fn sandboxed(mut self) -> Self {
        let Some(home) = crate::paths::Home::from_env() else {
            return self;
        };
        let mut facts = Facts::from_env(&home, self.registry.key_names());
        // Instructions that the user installed: the model has to read them
        let skills = match &self.resume {
            Some(resume) => {
                let skills = resume.opened.started.skills.iter();
                skills.map(|skill| skill.to_skill()).collect()
            }
            None => self.skills.skills().to_vec(),
        };
        let users = skills
            .into_iter()
            .filter(|s| matches!(s.source, SkillSource::User { .. }));
        facts.tools.extend(users.map(|skill| skill.dir));
        self.sandbox = Sandbox::new(self.prompt.workspace_root(), facts);
        self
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
    /// The conversation sent to the model. The agent gets all of it before each request
    history: Vec<Arc<Message>>,
    /// Its first message is a checkpoint: it stands for everything before
    checkpoint: bool,
    gauge: Gauge,
    /// The last reply was cut off because the context window was full
    full: bool,
    compaction: CompactionConfig,
    auto: Auto,
    /// Token totals, one entry per model in order of first use
    usage: Vec<UsageRow>,
    /// The part that sub-agents took
    agents_usage: Vec<UsageRow>,
    web_requests: u64,
    approval: ApprovalPolicy,
    max_requests: Option<u32>,
    turns: u64,
    next_approval: u64,
    running: Option<Running>,
    /// The attached clients
    subscribers: Vec<Subscriber>,
    next_subscriber: u64,
    /// Every durable event so far, projected from its journal record: what an attaching client is replayed.
    /// Kept here rather than read back from the file, so it also works for a thread that isn't saved
    log: Vec<Arc<Envelope>>,
    /// What was taken back
    undone: Undone,
    /// Who records what happens to files, once the thread is saved
    steps: Option<(Recorder, Records)>,
    /// The turn each client_msg_id started
    sent: HashMap<String, u64>,
    waiting: Waiting,
    background: Background,
    /// What the user ran themself
    commands: Commands,
    /// Shared with the commands and the sub-agents
    sandbox: Sandbox,
    access: Access,
    /// It is a sub-agent's session
    child: Option<Child>,
    agent_limits: Limits,
    /// Startup warnings, part of every snapshot
    warnings: Vec<String>,
    /// A clone for each Attached, to detach with. Weak: the session ends when the last handle is gone
    inbox: mpsc::WeakUnboundedSender<Inbox>,
    status: watch::Sender<Status>,
    activity: u64,
    /// `daemon.shutdown` was accepted: end once it is answered
    shutdown: bool,
    /// The host is about to replace this process: nothing may change any more
    frozen: bool,
    /// For the clients that come back after an upgrade, or after one that failed
    announce: Option<Announce>,
    started: Instant,
    thread: ThreadState,
    projector: Projector,
    #[cfg(test)]
    manual: Option<std::sync::mpsc::Sender<ManualRun>>,
}

/// The session's thread on disk
struct ThreadState {
    id: ThreadId,
    store: Option<ThreadStore>,
    /// Held from the first record (or the start, when the host locked it) until the session ends
    lock: Option<Arc<ThreadLock>>,
    /// None until the first user message. A detached one (nothing written) when the thread isn't persisted
    journal: Option<Journal>,
}

/// An attached client
struct Subscriber {
    id: u64,
    approvals: bool,
    events: mpsc::Sender<Arc<Envelope>>,
}

/// The model request being streamed, for clients that attach in the middle of it
struct Request {
    number: u32,
    started: Instant,
    text: String,
    tools: Vec<String>,
    /// `thinking_started` was sent
    thinking: bool,
}

/// The turn in progress
struct Running {
    turn: u64,
    kind: Option<TurnKind>,
    /// The first message of this turn in the history
    first_message: usize,
    /// The compaction that runs
    compacting: Option<Compacting>,
    /// What `/compact` was told to pay attention to
    focus: Option<String>,
    /// `/compact` is over, whether it worked or not
    compacted: bool,
    /// The request failed: what the clients were told, and until when it waits
    retry: Option<(RetryInfo, Until)>,
    /// It went on failing until the agent gave up
    gave_up: bool,
    /// What the provider said about the room for the current request
    room: Room,
    /// The tokens of the current request
    tokens: Usage,
    /// The model serving this turn, so usage is attributed to it even if the model changes later
    model: &'static Model,
    effort: Option<&'static str>,
    policy: ApprovalPolicy,
    max_requests: Option<u32>,
    /// Model requests made in this turn, over all its agent runs
    requests: u32,
    /// The request whose reply isn't complete yet
    request: Option<Request>,
    /// The current agent run's events. A new channel per run: when a run is stopped its receiver is dropped,
    /// so whatever the stopped task still sends goes nowhere
    events: mpsc::UnboundedReceiver<AgentEvent>,
    /// The agent task. None when a test drives the run
    handle: Option<JoinHandle<()>>,
    /// No agent runs: the turn waits for its sub-agents (agents.rs)
    waits: bool,
    /// The agent reported an error; the turn fails when the run ends
    error: Option<String>,
    /// Calls without a result yet, in reply order: they get one if the turn is cancelled
    unfinished: Vec<String>,
    /// The call that runs, and since when
    tool: Option<(String, Instant)>,
    /// The last background task there was before the current request
    last_task: u64,
    /// Calls capy itself denied, with what the model is told instead of "The user denied this action"
    denied: HashMap<String, String>,
    /// The policy denied a call in the current agent run
    denied_this_run: bool,
    /// A call was denied (by the user or the policy) in the current agent run: the agent skips the rest of its
    /// reply. Its result is journalled as `denied`, the others' as `skipped`
    refused: Option<String>,
    denials: u32,
    approval: Option<PendingApproval>,
    work: Work,
}

/// The room for the current request in the model's context window
#[derive(Default)]
struct Room {
    /// There is none: the request was refused, or the window filled up during the reply
    full: bool,
    /// The conversation was compacted for this request already
    compacted: bool,
}

impl Running {
    /// The error when the turn may not make another request
    fn out_of_requests(&self) -> Option<String> {
        let max = self.max_requests.filter(|max| self.requests >= *max)?;
        Some(format!("stopped: reached --max-turns {max}"))
    }

    /// The request was refused, and is made once more in another way
    fn repeat_request(&mut self) {
        self.request = None;
        self.requests = self.requests.saturating_sub(1);
    }
}

struct PendingApproval {
    info: ApprovalInfo,
    reply: Reply,
}

/// What waits for the user's answer
enum Reply {
    Run(oneshot::Sender<bool>),
    Access {
        what: What,
        write: bool,
        reply: oneshot::Sender<Result<String, String>>,
    },
}

impl Session {
    /// Start the session on `runtime`. It has no clients yet
    pub fn spawn(config: Config, runtime: &tokio::runtime::Handle) -> Handle {
        let (inbox, inbox_rx) = mpsc::unbounded_channel();
        let (status, status_rx) = watch::channel(Status {
            state: State::Idle,
            clients: 0,
            approvers: 0,
            approval: None,
            saved: false,
            tasks: 0,
            no_key: false,
            activity: 0,
            ended: false,
        });
        let Config {
            registry,
            mut prompt,
            skills,
            model,
            effort,
            approval,
            max_requests,
            compaction,
            mut warnings,
            notices,
            store,
            lock,
            resume,
            carry,
            thread_model,
            sandbox,
            role,
            agent_limits,
            #[cfg(test)]
            manual,
        } = config;
        let projector = Projector::new(registry, vec![model]);
        let root = prompt.workspace_root().to_path_buf();
        // A resumed thread keeps its own effort unless the host picks the model (capy -p), or its model is gone
        let mut host_effort = resume.is_none() || !thread_model;
        let mut session = match resume {
            None => {
                // Skills are discovered once and their metadata goes into the system prompt
                prompt.set_skills_section(skills.render_prompt_section());
                Session {
                    registry,
                    prompt,
                    skills,
                    model,
                    efforts: HashMap::new(),
                    history: Vec::new(),
                    checkpoint: false,
                    gauge: Gauge::default(),
                    full: false,
                    compaction,
                    auto: Auto::default(),
                    usage: Vec::new(),
                    agents_usage: Vec::new(),
                    web_requests: 0,
                    approval,
                    max_requests,
                    turns: 0,
                    next_approval: 0,
                    running: None,
                    subscribers: Vec::new(),
                    next_subscriber: 0,
                    log: Vec::new(),
                    undone: Undone::default(),
                    steps: None,
                    sent: HashMap::new(),
                    waiting: Waiting::default(),
                    background: Background::new(&root),
                    commands: Commands::default(),
                    sandbox,
                    access: Access::default(),
                    child: role.map(Child::new),
                    agent_limits,
                    warnings: Vec::new(),
                    inbox: inbox.downgrade(),
                    status,
                    activity: 0,
                    shutdown: false,
                    frozen: false,
                    announce: None,
                    started: Instant::now(),
                    thread: ThreadState {
                        id: lock.as_ref().map_or_else(ThreadId::new, |lock| lock.id()),
                        store,
                        lock,
                        journal: None,
                    },
                    projector,
                    #[cfg(test)]
                    manual,
                }
            }
            Some(Resume { lock, opened }) => {
                let Opened {
                    journal,
                    started,
                    records,
                    history,
                    totals,
                    repair,
                } = opened;
                // The frozen prompt (skills section included) and catalog, so the system prompt is byte-identical
                // and the provider's prompt cache still applies
                let catalog = SkillCatalog::from_skills(
                    started
                        .skills
                        .iter()
                        .map(|skill| skill.to_skill())
                        .collect(),
                    None,
                );
                let mut session = Session {
                    registry,
                    prompt: started.prompt.clone(),
                    skills: catalog,
                    model,
                    efforts: HashMap::new(),
                    history,
                    checkpoint: false,
                    gauge: Gauge::default(),
                    full: false,
                    compaction,
                    auto: Auto::default(),
                    usage: Vec::new(),
                    agents_usage: Vec::new(),
                    web_requests: 0,
                    approval,
                    max_requests,
                    turns: totals.next_turn.saturating_sub(1),
                    next_approval: 0,
                    running: None,
                    subscribers: Vec::new(),
                    next_subscriber: 0,
                    log: Vec::new(),
                    undone: Undone::of(&records),
                    steps: None,
                    sent: HashMap::new(),
                    waiting: Waiting::default(),
                    background: Background::new(&root),
                    commands: Commands::default(),
                    sandbox,
                    access: Access::default(),
                    child: role.map(Child::new),
                    agent_limits,
                    warnings: Vec::new(),
                    inbox: inbox.downgrade(),
                    status,
                    activity: 0,
                    shutdown: false,
                    frozen: false,
                    announce: None,
                    started: Instant::now(),
                    thread: ThreadState {
                        id: lock.id(),
                        store,
                        lock: Some(lock),
                        journal: Some(journal),
                    },
                    projector,
                    #[cfg(test)]
                    manual,
                };
                session.projector.saved = true;
                session.keep_logs();
                session.access.is_new = !started.sandbox;
                if thread_model && let Some(warning) = session.restore_model(&totals) {
                    warnings.push(warning);
                    host_effort = true;
                }
                if repair.truncated_bytes > 0 {
                    let saved = repair
                        .saved_to
                        .as_ref()
                        .map(|path| format!("; the cut-off lines are in {}", path.display()))
                        .unwrap_or_default();
                    warnings.push(format!(
                        "⚠ The end of this thread's journal was damaged and cut off ({} bytes{saved})",
                        repair.truncated_bytes
                    ));
                }
                // Usage, web requests and approval ids come from the same events the client replays
                for record in &records {
                    if let RecordBody::Approval {
                        approval_id: Some(id),
                        ..
                    } = record.body
                    {
                        session.next_approval = session.next_approval.max(id);
                    }
                    if let RecordBody::UserMessage(message) = &record.body
                        && let Some(id) = &message.client_msg_id
                    {
                        session.sent.insert(id.clone(), message.turn);
                    }
                    session
                        .waiting
                        .restore(record, journal_blobs(&session.thread));
                    session.background.restore(record);
                    session.restore_access(record);
                    if let Some(event) = session.projector.project(record) {
                        session.fold(&event);
                        session.log.push(Arc::new(Envelope {
                            seq: Some(record.seq),
                            event,
                        }));
                    }
                }
                session.take_up(&undo::Past::new(records));
                session.tasks_lost();
                session
            }
        };
        if host_effort && let Some(level) = effort {
            session.set_effort(level);
        }
        if let Some(carry) = carry {
            session.take_over(carry);
        }
        if session.child.is_none() {
            session.sandbox.set_thread(&session.thread.id.to_string());
        }
        warnings.extend(session.sandbox_warnings());
        session.warnings = warnings;
        if let Some(notices) = notices {
            notices.attach(&inbox);
        }
        session.publish();
        runtime.spawn(session.run(inbox_rx));
        Handle {
            inbox,
            status: status_rx,
        }
    }

    /// A resumed thread goes on with the model and effort it had. A model that is not configured any more falls
    /// back to the default, with a warning
    fn restore_model(&mut self, totals: &thread::journal::Totals) -> Option<String> {
        let name = totals.model.as_deref()?;
        let Some(model) = self.projector.find(name) else {
            return Some(format!(
                "⚠ This thread used `{name}`, which is not configured any more; using `{}`",
                self.model.name()
            ));
        };
        self.model = model;
        if let Some(level) = totals
            .effort
            .as_deref()
            .and_then(|effort| model.efforts.iter().copied().find(|&l| l == effort))
        {
            self.set_effort(level);
        }
        None
    }

    fn snapshot(&self) -> Snapshot {
        let journal = self.thread.journal.as_ref();
        Snapshot {
            thread_id: journal.map(|_| self.thread.id),
            last_seq: journal.and_then(|j| j.next_seq().checked_sub(1)),
            workspace_root: self.prompt.workspace_root().to_path_buf(),
            project_dir: self.prompt.history_dir(),
            state: self.state(),
            model: self.model_info(self.model),
            usage: self.usage.clone(),
            agents_usage: self.agents_usage.clone(),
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
            warnings: self.warnings.clone(),
            queue: self.waiting.list(),
            tasks: self.background.tasks.list(),
            context: (!self.history.is_empty()).then(|| self.context()),
            sandbox: self.sandbox.info(),
        }
    }

    /// Take a client in. The session handles one message at a time, so the snapshot, the replay, the turn in
    /// progress and the start of the queue all belong to the same moment
    fn attach(&mut self, attach: Attach) -> Option<Attached> {
        if self.frozen {
            return None;
        }
        let inbox = self.inbox.upgrade()?;
        let (events, queue) = mpsc::channel(attach.queue);
        self.next_subscriber += 1;
        let id = self.next_subscriber;
        let replay = self
            .log
            .iter()
            .filter(|_| attach.replay)
            .filter(|envelope| envelope.seq > attach.resume_after)
            .cloned()
            .collect();
        let attached = Attached {
            snapshot: self.snapshot(),
            replay,
            synced: Event::Synced {
                turn: self.in_progress().map(Box::new),
            },
            events: queue,
            id,
            inbox,
        };
        self.subscribers.push(Subscriber {
            id,
            approvals: attach.approvals,
            events,
        });
        self.activity += 1;
        self.greet();
        Some(attached)
    }

    /// What a client attaching now can't learn from the durable events
    fn in_progress(&self) -> Option<InProgress> {
        let running = self.running.as_ref()?;
        let request = running.request.as_ref();
        Some(InProgress {
            turn: running.turn,
            request: request.map(|request| request.number),
            elapsed_ms: request.map_or(0, |r| r.started.elapsed().as_millis() as u64),
            partial_text: request.map(|r| r.text.clone()).unwrap_or_default(),
            started_tools: request.map(|r| r.tools.clone()).unwrap_or_default(),
            thinking: request.is_some_and(|r| r.thinking),
            pending_approval: running.approval.as_ref().map(|a| a.info.clone()),
            tool: running.tool.as_ref().map(|(call_id, since)| RunningTool {
                call_id: call_id.clone(),
                elapsed_ms: since.elapsed().as_millis() as u64,
            }),
            compacting: running.compacting.as_ref().map(|c| CompactingInfo {
                trigger: c.trigger,
                elapsed_ms: c.started.elapsed().as_millis() as u64,
            }),
            retry: running.retry.as_ref().map(|(retry, until)| RetryInfo {
                wait_ms: until.left().as_millis() as u64,
                ..retry.clone()
            }),
        })
    }

    fn approvers(&self) -> usize {
        self.subscribers.iter().filter(|s| s.approvals).count()
    }

    /// Tell the host what changed, if anything did
    fn publish(&self) {
        let status = Status {
            state: self.state(),
            clients: self.subscribers.len(),
            approvers: self.approvers(),
            approval: self
                .running
                .as_ref()
                .and_then(|running| running.approval.as_ref())
                .map(|approval| approval.info.approval_id),
            saved: self.projector.saved,
            tasks: self.background.open(),
            no_key: key_status(self.model) == KeyStatus::Missing,
            activity: self.activity,
            ended: false,
        };
        self.status.send_if_modified(|current| {
            let changed = *current != status;
            if changed {
                *current = status;
            }
            changed
        });
    }

    fn state(&self) -> State {
        match &self.running {
            None => State::Idle,
            Some(running) if running.approval.is_some() => State::Approval,
            Some(_) => State::Running,
        }
    }

    async fn run(mut self, mut inbox: mpsc::UnboundedReceiver<Inbox>) {
        enum Next {
            Task(Change),
            Wake,
            Step(News),
            Agent(Option<AgentEvent>),
            Inbox(Option<Inbox>),
        }
        self.finish_undo().await;
        loop {
            let next = tokio::select! {
                // The agent's events first, so a burst is folded in before the next command. Tasks before them: a
                // task has started before the result of the call that says so
                biased;
                // Whoever runs a tool waits for this
                step = undo::next_step(&mut self.steps) => Next::Step(step),
                change = self.background.news.next() => Next::Task(change),
                event = next_agent_event(&mut self.running) => Next::Agent(event),
                message = inbox.recv() => Next::Inbox(message),
                () = background::wake_time(self.background.wake), if self.running.is_none() && !self.frozen
                    => Next::Wake,
            };
            match next {
                Next::Task(change) => self.on_task(change),
                Next::Wake => self.wake(),
                Next::Step(step) => self.on_step(step),
                Next::Agent(event) => self.on_agent(event).await,
                // Every handle is gone: nobody will see the rest of the turn
                Next::Inbox(None) => break,
                Next::Inbox(Some(message)) => {
                    // Whatever the agent sent before this message arrived happened before it: fold it in first,
                    // so a cancel still counts the usage already reported and a reply sees the latest state
                    self.drain_agent().await;
                    match message {
                        Inbox::Close { end, reply } => {
                            self.close(end, ClosingReason::Shutdown).await;
                            let _ = reply.send(());
                            return;
                        }
                        Inbox::CloseIfUnattended(reply) => {
                            // Nobody could come back to the tasks of a thread that isn't saved
                            let unattended = self.subscribers.is_empty()
                                && self.running.is_none()
                                && !(self.projector.saved && self.has_tasks());
                            if unattended {
                                self.close(End::Cancelled, ClosingReason::Idle).await;
                            }
                            let _ = reply.send(unattended);
                            if unattended {
                                return;
                            }
                        }
                        message => self.on_inbox(message).await,
                    }
                    if self.shutdown {
                        break;
                    }
                }
            }
            self.publish();
        }
        self.close(End::Cancelled, ClosingReason::Shutdown).await;
    }

    /// The end of the session: a running turn is stopped (and recorded so), the journal flushed, the clients told,
    /// and the lock released (unless the host holds it too)
    async fn close(&mut self, end: End, reason: ClosingReason) {
        match end {
            End::Cancelled => self.cancel_turn().await,
            End::Interrupted => {
                self.stop(
                    Outcome::Interrupted,
                    None,
                    thread::journal::INTERRUPTED_TEXT,
                    Synthetic::Interrupted,
                )
                .await
            }
        }
        self.finish_tasks().await;
        self.settle_steps().await;
        if let Some(journal) = &mut self.thread.journal
            && let Err(e) = journal.sync()
        {
            tracing::error!("couldn't sync the journal: {e}");
        }
        self.emit(Event::Closing {
            reason,
            reconnect: false,
        });
        self.subscribers.clear();
        self.thread.journal = None;
        self.thread.lock = None;
        self.publish();
        self.status.send_modify(|status| status.ended = true);
    }

    async fn cancel_turn(&mut self) {
        self.stop(
            Outcome::Cancelled,
            None,
            "Cancelled by the user",
            Synthetic::Cancelled,
        )
        .await;
    }

    async fn drain_agent(&mut self) {
        self.drain_tasks();
        while let Some(running) = self.running.as_mut().filter(|running| !running.waits) {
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
            // It takes long, and the turn goes on meanwhile
            Inbox::Request {
                command: Command::DiffGet { all },
                reply,
            } => match self.diff(all).await {
                Ok(later) => drop(tokio::spawn(async move {
                    let _ = reply.send(later.await);
                })),
                Err(e) => drop(reply.send(Err(e))),
            },
            Inbox::Request { command, reply } => {
                let result = self.on_command(command).await;
                // The client may have given up waiting; nothing to do then
                let _ = reply.send(result);
            }
            Inbox::Attach { attach, reply } => {
                if let Some(attached) = self.attach(attach) {
                    // If the connection is already gone, dropping this detaches it again
                    let _ = reply.send(attached);
                }
            }
            Inbox::Detach(id) => {
                self.subscribers.retain(|subscriber| subscriber.id != id);
                self.activity += 1;
            }
            Inbox::Mcp(notice) => self.emit(mcp_notice(notice)),
            Inbox::ExpireApproval { id, waited } => self.expire_approval(id, waited),
            Inbox::Freeze(reply) => {
                let _ = reply.send(self.freeze());
            }
            Inbox::Thaw(problem) => self.thaw(problem),
            Inbox::Notice { level, text } => self.emit(handover::notice(level, text)),
            // Handled by the loop
            Inbox::Close { .. } | Inbox::CloseIfUnattended(_) => {}
            #[cfg(test)]
            Inbox::Test(op) => self.on_test(op),
        }
    }

    async fn on_command(&mut self, command: Command) -> CommandResult {
        if self.frozen && handover::changes_something(&command) {
            return Err(handover::upgrading());
        }
        match command {
            Command::TurnSend(send) => self.send(send),
            Command::TurnSteer(send) => self.wait(send, WaitMode::Steer),
            Command::TurnQueue(send) => self.wait(send, WaitMode::Queue),
            Command::ThreadCompact { focus } => self.compact(focus),
            Command::UserRan(command) => self.user_command(command),
            Command::QueueList => Ok(Response::Queue {
                messages: self.waiting.list(),
            }),
            Command::QueueTake { id } => self.take_back(id),
            Command::TaskList => Ok(Response::Tasks {
                tasks: self.background.tasks.list(),
            }),
            Command::TaskOutput { id } => self.task_output(id),
            Command::TaskStop { id } => self.stop_task(id),
            Command::TurnCancel => {
                self.cancel_turn().await;
                Ok(Response::Empty {})
            }
            Command::ApprovalAnswer {
                approval_id,
                allow,
                scope,
            } => self.answer(approval_id, allow, scope),
            Command::AccessAllow {
                what,
                write,
                until,
                sure,
            } => self.allow(&what, write, until, sure),
            Command::AccessClose { what, until } => self.close_access(what, until),
            Command::SandboxGet => self.sandbox_reply(None),
            Command::SandboxSet { on } => self.switch_sandbox(on),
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
                    Topic::Config => self
                        .registry
                        .describe_with(self.prompt.instructions_found()),
                    Topic::Skills => self.skills.describe(crate::ui::is_builtin_command),
                    Topic::Mcp => crate::mcp::status(),
                },
            }),
            Command::DaemonStatus => Ok(Response::Status(HostStatus {
                version: crate::proto::VERSION.to_string(),
                pid: std::process::id(),
                uptime_ms: self.started.elapsed().as_millis() as u64,
                state: self.state(),
                clients: self.subscribers.len(),
                tasks: self.background.tasks.running(),
                mcp: crate::mcp::servers(),
                upgrade: None,
            })),
            Command::DaemonUpgrade { .. } => Err(CommandError::new(
                ErrorCode::UnknownMethod,
                "this thread has no background process to upgrade",
            )),
            Command::DaemonShutdown { force } => {
                if (self.running.is_some() || self.has_tasks()) && !force {
                    return Err(CommandError::busy());
                }
                self.cancel_turn().await;
                self.shutdown = true;
                Ok(Response::Empty {})
            }
            Command::UndoPreview { turn } => self.preview_undo(turn).await,
            Command::UndoApply { turn, token } => self.undo(turn, token).await,
            Command::UndoRedo { undone } => self.redo(undone).await,
            Command::DiffGet { all } => self.diff(all).await?.await,
            Command::Ping => Ok(Response::Empty {}),
        }
    }

    /// turn.send: check, expand, record the user message and start the agent
    fn send(&mut self, send: TurnSend) -> CommandResult {
        // Sent again after a reconnect: the first one arrived
        if let Some(&turn) = send.client_msg_id.as_ref().and_then(|id| self.sent.get(id)) {
            return Ok(Response::Turn { turn });
        }
        if self.running.is_some() {
            return Err(CommandError::busy());
        }
        let (content, shown) = self.prepare(&send)?;
        self.open_for_turn(&send.open, send.no_sandbox)?;
        // The thread comes into being with its first message
        self.ensure_thread();
        let turn = self.begin_turn(
            None,
            send.approval.unwrap_or(self.approval),
            send.max_requests.or(self.max_requests),
        );
        self.tell_about_tasks();
        self.tell_about_commands();
        self.user_message(send.client_msg_id, None, &shown, content);
        self.start_run();
        Ok(Response::Turn { turn })
    }

    /// What the model gets for a message, and what the screen shows. Fails when the model can't take it
    fn prepare(&self, send: &TurnSend) -> Result<(Vec<UserContent>, String), CommandError> {
        let TurnSend {
            text,
            images,
            expand_skills,
            ..
        } = send;
        let model = self.running_model();
        // A switch can also leave images in the conversation sent on the next turn
        if !model.vision
            && (!images.is_empty()
                || self
                    .history
                    .iter()
                    .any(|m| matches!(&**m, Message::User(content) if has_image(content))))
        {
            return Err(CommandError::new(
                ErrorCode::NoVision,
                format!(
                    "{} can't see images; use /model to switch to a model with vision",
                    model.id
                ),
            ));
        }
        // Slash skill invocation: send the skill's SKILL.md body (plus folder path and args) to the model
        // while the short typed command stays on screen
        let invocation = expand_skills
            .then(|| skills::parse_invocation(text, &self.skills, crate::ui::is_builtin_command))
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
        for image in images {
            content.push(UserContent::Image {
                mime: image.mime.clone(),
                data: image.data.clone(),
            });
        }
        Ok((content, shown_text(text, images)))
    }

    /// Put a user message into the running turn: record it, tell the clients, add it to the history
    fn user_message(
        &mut self,
        client_msg_id: Option<String>,
        waiting: Option<u64>,
        shown: &str,
        mut content: Vec<UserContent>,
    ) {
        if let Some(news) = self.take_news() {
            content.insert(0, UserContent::Text(news));
        }
        // Every caller has just started a turn or is in one
        let turn = self.turns;
        self.background.heard_user();
        if let Some(id) = &client_msg_id {
            self.sent.insert(id.clone(), turn);
        }
        self.add_message(
            thread::journal::UserMessage {
                turn,
                client_msg_id,
                shown: shown.to_string(),
                content: Vec::new(),
                waiting,
                tasks: Vec::new(),
                commands: Vec::new(),
                from_capy: false,
                note: false,
            },
            content,
        )
    }

    /// Record a user message, tell the clients, and add it to the history
    fn add_message(&mut self, message: thread::journal::UserMessage, content: Vec<UserContent>) {
        self.durable(
            |journal| journal.user_message(message.clone(), &content),
            || RecordBody::UserMessage(message.clone()),
        );
        self.history.push(Arc::new(Message::User(content)));
    }

    /// Create the thread's journal (and take its lock) if it has none yet. When it can't be written, the thread
    /// goes on without being saved and the client is told once
    fn ensure_thread(&mut self) {
        if self.thread.journal.is_some() {
            return;
        }
        let id = self.thread.id;
        let started = ThreadStarted::new(id, &self.prompt, self.skills.skills());
        let mut problem = None;
        let journal = match self.thread.store.as_ref().filter(|store| store.persists()) {
            Some(store) => {
                let lock = match &self.thread.lock {
                    Some(lock) => Ok(lock.clone()),
                    None => store.lock(id).map(Arc::new),
                };
                let created =
                    lock.and_then(|lock| Ok((store.create(&lock, started.clone())?, lock)));
                match created {
                    Ok((journal, lock)) => {
                        self.thread.lock = Some(lock);
                        self.projector.saved = true;
                        Some(journal)
                    }
                    Err(e) => {
                        problem = Some(e);
                        None
                    }
                }
            }
            None => None,
        };
        let journal = journal.unwrap_or_else(|| {
            let mut journal = Journal::detached(id, ThreadMeta::new(&started), 0);
            // A detached journal only fails on a record over the line limit; thread_started never is one
            let _ = journal.append(RecordBody::ThreadStarted(Box::new(started.clone())));
            journal
        });
        let first = Record {
            seq: 0,
            ts: thread::now_ms(),
            body: RecordBody::ThreadStarted(Box::new(started)),
        };
        self.thread.journal = Some(journal);
        if let Some(e) = problem {
            self.not_saved(&e);
        }
        if let Some(event) = self.projector.project(&first) {
            self.emit_seq(Some(0), event);
        }
        self.record_openings();
    }

    /// Writing the thread failed: say so, and carry on with a journal that keeps nothing
    fn not_saved(&mut self, error: &thread::Error) {
        self.emit(Event::Notice {
            level: Level::Warn,
            show: Show::Toast,
            text: format!("Couldn't save this thread ({error}); it can't be resumed"),
        });
    }

    /// Record a durable event, then emit what the written record projects to. `write` appends it to the journal;
    /// `fallback` is the record when there is no journal yet (or it refused the record): it is emitted without a seq
    fn durable(
        &mut self,
        write: impl Fn(&mut Journal) -> Result<Record, thread::Error>,
        fallback: impl FnOnce() -> RecordBody,
    ) {
        let written = match &mut self.thread.journal {
            None => None,
            Some(journal) => match write(journal) {
                Ok(record) => Some(record),
                Err(e) if journal.is_persistent() => {
                    // Keep going without the file: the conversation matters more than its copy on disk
                    self.lose_journal(&e);
                    let journal = self.thread.journal.as_mut();
                    journal.and_then(|journal| write(journal).ok())
                }
                Err(_) => None,
            },
        };
        let (seq, record) = match written {
            Some(record) => (Some(record.seq), record),
            None => (
                None,
                Record {
                    seq: 0,
                    ts: thread::now_ms(),
                    body: fallback(),
                },
            ),
        };
        self.recorded(&record, seq);
    }

    /// Writing failed: go on without the file
    fn lose_journal(&mut self, error: &thread::Error) {
        if let Some(journal) = &mut self.thread.journal {
            *journal = journal.detach();
        }
        self.projector.saved = false;
        self.not_saved(error);
    }

    /// A record is written: tell the clients
    fn recorded(&mut self, record: &Record, seq: Option<u64>) {
        self.undone.see(record);
        if let Some(event) = self.projector.project(record) {
            self.fold(&event);
            self.emit_seq(seq, event);
        }
    }

    /// A durable record that needs nothing from the journal but appending
    fn record(&mut self, body: RecordBody) {
        let fallback = body.clone();
        self.durable(|journal| journal.append(body.clone()), || fallback);
    }

    /// Fold an event into the totals the session keeps from its events: usage and billed web requests
    fn fold(&mut self, event: &Event) {
        if let Event::Usage {
            model,
            id,
            usage,
            web_requests,
            price,
            agent,
        } = event
        {
            self.web_requests += web_requests;
            if usage.is_empty() {
                return;
            }
            let row = UsageRow {
                model: model.clone(),
                id: id.clone(),
                usage: *usage,
                price: *price,
            };
            if agent.is_some() {
                add_row(&mut self.agents_usage, row.clone());
            }
            add_row(&mut self.usage, row);
        }
    }

    /// Open a turn on the current model and announce it
    fn begin_turn(
        &mut self,
        kind: Option<TurnKind>,
        policy: ApprovalPolicy,
        max_requests: Option<u32>,
    ) -> u64 {
        self.turns += 1;
        let turn = self.turns;
        self.keep_logs();
        let effort = self.effort_for(self.model);
        // A placeholder receiver until start_run gives the turn its first agent run
        let (_, events) = mpsc::unbounded_channel();
        self.running = Some(Running {
            turn,
            kind,
            first_message: self.history.len(),
            compacting: None,
            focus: None,
            compacted: false,
            retry: None,
            gave_up: false,
            room: Room::default(),
            tokens: Usage::default(),
            model: self.model,
            effort,
            policy,
            max_requests,
            requests: 0,
            request: None,
            events,
            handle: None,
            waits: false,
            error: None,
            unfinished: Vec::new(),
            tool: None,
            last_task: self.background.tasks.last_id(),
            denied: HashMap::new(),
            denied_this_run: false,
            refused: None,
            denials: 0,
            approval: None,
            work: Work::default(),
        });
        self.record(RecordBody::TurnStarted {
            turn,
            model: self.model.name(),
            effort: effort.map(str::to_string),
            kind,
        });
        self.sandbox_seen();
        turn
    }

    /// Start an agent run of the current turn with the history so far
    fn start_run(&mut self) {
        let system = self.system();
        let root = self.prompt.workspace_root().to_path_buf();
        let tasks = self.background.tasks.clone();
        let kit = self.kit();
        let agent = self.child.as_ref().map(|child| child.role.title.clone());
        let recorder = self.recorder();
        let turn = self.running.as_ref().map_or(0, |running| running.turn);
        if let Some(recorder) = &recorder {
            recorder.get_ready(turn);
        }
        #[cfg(test)]
        let manual = self.manual.clone();
        let Some(running) = &mut self.running else {
            return;
        };
        let sandbox = match self.child {
            Some(_) => self.sandbox.clone(),
            None => self.sandbox.asking(access::whom(running.policy)),
        };
        let host = tools::Host {
            root,
            tasks,
            kit,
            model: running.model,
            agent,
            sandbox,
            steps: recorder.map(|recorder| Steps {
                recorder,
                turn: running.turn,
            }),
        };
        let (tx, events) = mpsc::unbounded_channel();
        running.events = events;
        running.waits = false;
        running.denied_this_run = false;
        running.refused = None;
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
            host,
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
        let answers = matches!(
            event,
            Some(
                AgentEvent::Stream(_)
                    | AgentEvent::Answered
                    | AgentEvent::Reply(_)
                    | AgentEvent::Compacted(_)
                    | AgentEvent::ForgetThinking
                    | AgentEvent::TooLong
            )
        );
        if answers && running.retry.take().is_some() {
            self.emit(Event::Retry { retry: None });
        }
        let Some(running) = &mut self.running else {
            return;
        };
        let Some(event) = event else {
            // The agent always ends with Done; without it the task died (a panic)
            let error = running
                .error
                .take()
                .unwrap_or_else(|| "the agent stopped unexpectedly".to_string());
            self.end(Outcome::Failed, Some(error)).await;
            return;
        };
        match event {
            AgentEvent::Step(reply) => {
                // The agent waits here. Once it goes on, it may start a task before its reply is seen here
                running.last_task = self.background.tasks.last_id();
                // If the agent is already gone, the news is in the history for the next turn
                let _ = reply.send(self.next_step());
            }
            AgentEvent::Compacted(result) => self.compacted(result),
            AgentEvent::TooLong => {
                running.repeat_request();
                running.room.full = true;
            }
            AgentEvent::RequestStart => {
                if let Some(error) = running.out_of_requests() {
                    self.stop(
                        Outcome::Failed,
                        Some(error),
                        "Not run: the turn was stopped",
                        Synthetic::Cancelled,
                    )
                    .await;
                    return;
                }
                running.requests += 1;
                running.tokens = Usage::default();
                let request = running.requests;
                running.request = Some(Request {
                    number: request,
                    started: Instant::now(),
                    text: String::new(),
                    tools: Vec::new(),
                    thinking: false,
                });
                self.emit(Event::RequestStarted { turn, request });
            }
            AgentEvent::Stream(StreamEvent::TextDelta(text)) => {
                if let Some(request) = &mut running.request {
                    request.text.push_str(&text);
                }
                self.emit(Event::TextDelta { text })
            }
            AgentEvent::Stream(StreamEvent::ToolCallStart { name }) => {
                if let Some(request) = &mut running.request {
                    request.tools.push(name.clone());
                }
                self.emit(Event::ToolCallStarted { name })
            }
            AgentEvent::Stream(StreamEvent::Usage(usage)) => {
                let model = running.model;
                running.tokens.add(usage);
                self.add_usage(model, usage, 0);
            }
            // Thinking isn't sent, only that it started: clients show a timer. Done never reaches here: the agent
            // sends Reply
            AgentEvent::Stream(StreamEvent::ThinkingDelta(_)) => {
                if let Some(request) = &mut running.request
                    && !std::mem::replace(&mut request.thinking, true)
                {
                    self.emit(Event::ThinkingStarted);
                }
            }
            AgentEvent::Stream(StreamEvent::Done(_)) => {}
            // The journal keeps it. If the thread is opened again it is refused, and left out, again
            AgentEvent::ForgetThinking => {
                running.repeat_request();
                crate::llm::forget_thinking(&mut self.history);
                self.gauge = Gauge::default();
            }
            AgentEvent::Reply(reply) => {
                running.request = None;
                running.room.full = reply.stop == StopReason::ContextFull;
                if !running.room.full {
                    running.room.compacted = false;
                }
                self.full = running.room.full;
                let tokens = running.tokens;
                for call in reply.tool_calls() {
                    running.unfinished.push(call.id.clone());
                    running.work.called(call);
                }
                // The journal counts a turn's requests from 0
                let request = running.requests.saturating_sub(1);
                let stored: thread::journal::StoredAssistant = (&reply).into();
                // Some servers don't report usage
                let context_tokens = (tokens.total() > tokens.output).then(|| tokens.total());
                self.durable(
                    |journal| journal.assistant_message(turn, request, &reply, context_tokens),
                    || RecordBody::AssistantMessage {
                        turn,
                        request,
                        message: stored.clone(),
                        context_tokens,
                    },
                );
                // The history keeps the full reply (including thinking); the next request must send it back unchanged
                self.history.push(Arc::new(Message::Assistant(reply)));
                self.measured(context_tokens);
                self.tell_context();
            }
            AgentEvent::Approve {
                call,
                reason,
                opens,
                reply,
            } => self.approve(call, reason, opens, reply),
            AgentEvent::Access {
                call,
                request,
                reply,
            } => self.ask_access(call, request, reply),
            AgentEvent::Retry(retry) => {
                // The one for a summary doesn't count as a request
                if running.request.is_some() {
                    running.repeat_request();
                }
                running.retry = Some((retry.clone(), Until::after(retry.wait())));
                self.emit(Event::Retry { retry: Some(retry) });
            }
            AgentEvent::Answered => {}
            AgentEvent::StartAgent { call, reply } => {
                // If the agent is gone, so is the turn, and this event never arrives
                let _ = reply.send(self.start_agent(&call));
            }
            AgentEvent::ToolStart(call_id) => {
                running.tool = Some((call_id.clone(), Instant::now()));
                self.emit(Event::ToolStarted { call_id });
            }
            AgentEvent::WebRequest => {
                let model = running.model;
                self.add_usage(model, Usage::default(), 1);
            }
            AgentEvent::ToolResult(mut result) => {
                if let Some(message) = running.denied.get(&result.call_id) {
                    result.content = message.clone();
                }
                running.unfinished.retain(|id| *id != result.call_id);
                running.tool = None;
                let synthetic = match &running.refused {
                    Some(id) if *id == result.call_id => Some(Synthetic::Denied),
                    Some(_) => Some(Synthetic::Skipped),
                    None => None,
                };
                self.tool_result(turn, &result, synthetic);
                self.history.push(Arc::new(Message::ToolResult(result)));
                self.tell_context();
            }
            AgentEvent::Error(error) => {
                running.request = None;
                running.error = Some(error);
            }
            AgentEvent::GaveUp(error) => {
                running.request = None;
                running.gave_up = true;
                running.error = Some(error);
            }
            AgentEvent::Done => self.run_done().await,
        }
    }

    /// Record a tool result and tell the clients (a cancelled one is kept out of the events by the projection)
    fn tool_result(&mut self, turn: u64, result: &ToolResult, synthetic: Option<Synthetic>) {
        // One that was stopped has no end
        if let Some(running) = self.running.as_mut().filter(|_| synthetic.is_none()) {
            running.work.ended(result);
        }
        self.durable(
            |journal| journal.tool_result(turn, result, synthetic),
            || {
                RecordBody::ToolResult(StoredToolResult {
                    turn,
                    call_id: result.call_id.clone(),
                    content: result.content.clone(),
                    is_error: result.is_error,
                    images: result
                        .images
                        .iter()
                        .map(|image| thread::journal::BlobImage {
                            mime: image.mime.clone(),
                            blob: String::new(),
                        })
                        .collect(),
                    synthetic,
                })
            },
        );
    }

    /// An agent run finished: end the turn, or (deny-continue) give the model another run to adapt
    async fn run_done(&mut self) {
        let Some(running) = &mut self.running else {
            return;
        };
        if let Some(error) = running.error.take() {
            return self.end(Outcome::Failed, Some(error)).await;
        }
        if !running.denied_this_run {
            let no_more = running.out_of_requests();
            return match self.needs_agents() {
                false => self.end(Outcome::Completed, None).await,
                // It couldn't read the reports any more, so don't pay for them
                true if no_more.is_some() => self.end(Outcome::Failed, no_more).await,
                true => self.go_on_with_agents(),
            };
        }
        if running.denials >= MAX_DENIALS {
            let error = format!(
                "stopped after {} denied actions (use --allow-risky to run them)",
                running.denials
            );
            return self.end(Outcome::Failed, Some(error)).await;
        }
        // The run ended on a denial, so the model gets another request with the results
        running.handle = None;
        self.start_run();
    }

    /// A call needs approval. Ask the clients, or let the policy decide at once
    fn approve(
        &mut self,
        call: ToolCall,
        reason: &'static str,
        opens: Vec<Opening>,
        reply: oneshot::Sender<bool>,
    ) {
        self.next_approval += 1;
        let approval_id = self.next_approval;
        let info = ApprovalInfo {
            approval_id,
            call_id: call.id.clone(),
            title: tools::describe(&call),
            reason: reason.to_string(),
            preview: tools::preview(&call),
            opens: opens
                .iter()
                .map(|opening| self.sandbox.show_text(&opening.what))
                .collect(),
            access: None,
        };
        self.emit(Event::ApprovalRequested(info.clone()));
        let Some(running) = &mut self.running else {
            return;
        };
        let allowed = match running.policy {
            ApprovalPolicy::Ask => {
                let reply = Reply::Run(reply);
                running.approval = Some(PendingApproval { info, reply });
                return;
            }
            ApprovalPolicy::Allow => true,
            ApprovalPolicy::DenyContinue => {
                running
                    .denied
                    .insert(call.id.clone(), denial_message(reason));
                running.denied_this_run = true;
                running.refused = Some(call.id.clone());
                running.denials += 1;
                false
            }
        };
        // If the agent has already gone, nobody needs the answer
        let _ = reply.send(allowed);
        let turn = running.turn;
        self.record(RecordBody::Approval {
            turn,
            approval_id: Some(approval_id),
            call_id: call.id,
            reason: Some(reason.to_string()),
            allowed,
            by: ApprovalBy::Policy,
        });
    }

    /// approval.answer from a client. The first answer wins; a later one gets `stale`
    fn answer(&mut self, approval_id: u64, allow: bool, scope: Option<OpenUntil>) -> CommandResult {
        let until = scope.unwrap_or(OpenUntil::Once);
        // A key pressed in a hurry shouldn't last for ever: that takes `/allow`
        if until == OpenUntil::Always {
            return Err(CommandError::new(
                ErrorCode::InvalidParams,
                "for good, in all projects, only /allow opens something",
            ));
        }
        match self.resolve(approval_id, allow.then_some(until), ApprovalBy::Client) {
            Ok(true) => Ok(Response::Empty {}),
            Ok(false) => Err(CommandError::new(
                ErrorCode::Stale,
                "this approval was already answered",
            )),
            Err(problem) => Err(CommandError::new(ErrorCode::InvalidParams, problem)),
        }
    }

    /// Nobody was there to answer for `waited`: deny it, which ends the turn
    fn expire_approval(&mut self, approval_id: u64, waited: Duration) {
        // Someone who can answer is back
        if self.approvers() > 0 {
            return;
        }
        let call_id = self
            .running
            .as_ref()
            .and_then(|running| running.approval.as_ref())
            .map(|approval| approval.info.call_id.clone());
        let Some(call_id) = call_id else {
            return;
        };
        if self.resolve(approval_id, None, ApprovalBy::Policy) == Ok(true)
            && let Some(running) = &mut self.running
        {
            tracing::warn!("denied an approval that nobody answered");
            running.denied.insert(call_id, expired_message(waited));
        }
    }

    /// Answer the pending approval if it is this one. None is a no. False when it was answered already or the turn is
    /// over. An error: it couldn't be opened, and the question stays
    fn resolve(
        &mut self,
        approval_id: u64,
        until: Option<OpenUntil>,
        by: ApprovalBy,
    ) -> Result<bool, String> {
        let allow = until.is_some();
        let Some(running) = &mut self.running else {
            return Ok(false);
        };
        let pending = running
            .approval
            .take_if(|approval| approval.info.approval_id == approval_id);
        let Some(PendingApproval { info, reply }) = pending else {
            return Ok(false);
        };
        let turn = running.turn;
        // If the agent is already gone (it ended with an error), sending fails; ignore it
        match reply {
            Reply::Run(reply) => {
                if !allow {
                    running.refused = Some(info.call_id.clone());
                }
                let _ = reply.send(allow);
            }
            Reply::Access { what, write, reply } => match self.answer_access(&what, write, until) {
                Ok(result) => drop(reply.send(result)),
                Err(problem) => {
                    if let Some(running) = &mut self.running {
                        let reply = Reply::Access { what, write, reply };
                        running.approval = Some(PendingApproval { info, reply });
                    }
                    return Err(problem);
                }
            },
        }
        self.record(RecordBody::Approval {
            turn,
            approval_id: Some(approval_id),
            call_id: info.call_id,
            reason: Some(info.reason),
            allowed: allow,
            by,
        });
        Ok(true)
    }

    /// Stop the running turn early: abort the agent, give unfinished calls a result so the next request is
    /// valid, and end the turn. A no-op when idle
    async fn stop(
        &mut self,
        outcome: Outcome,
        error: Option<String>,
        unfinished: &str,
        synthetic: Synthetic,
    ) {
        let Some(running) = &mut self.running else {
            return;
        };
        // abort makes the agent task stop at its next await. Everything it holds gets dropped: the network reply
        // being read, a running shell command (shell.rs kills its process group). Wait for that, so a caller about
        // to exit doesn't leave a child behind
        if let Some(handle) = running.handle.take() {
            handle.abort();
            let _ = handle.await;
        }
        let Some(running) = &mut self.running else {
            return;
        };
        let turn = running.turn;
        let last_task = running.last_task;
        if running.request.is_some() {
            // The agent got a reply and started on it while it was being stopped. Nothing here knows of that reply
            self.background.tasks.kill_after(last_task, StoppedBy::User);
        }
        for call_id in std::mem::take(&mut running.unfinished) {
            // Its command may have gone to the background just before the agent was stopped. Then it wasn't stopped
            let task = self.background.tasks.of_call(&call_id, last_task);
            let result = ToolResult {
                call_id,
                content: match task {
                    Some((id, _)) => match self.background.tasks.agent_steps(id) {
                        Some(_) => tools::agent_started(id, None),
                        None => tools::in_background(id),
                    },
                    None => unfinished.to_string(),
                },
                is_error: task.is_none(),
                images: Vec::new(),
            };
            // Journalled so a resumed history is valid. Cancelled ones get no event: clients mark these calls at
            // turn_ended
            self.tool_result(turn, &result, task.is_none().then_some(synthetic));
            self.history.push(Arc::new(Message::ToolResult(result)));
        }
        self.end(outcome, error).await;
    }

    async fn end(&mut self, outcome: Outcome, error: Option<String>) {
        self.stop_agents(outcome).await;
        let changes = self.changes().await;
        let Some(running) = self.running.take() else {
            return;
        };
        self.activity += 1;
        if let Some(child) = &mut self.child {
            child.before += running.requests;
        }
        if outcome == Outcome::Cancelled {
            self.hush_agents();
        }
        self.access_ended();
        tracing::info!(
            "turn {} ended: {outcome:?} after {} requests",
            running.turn,
            running.requests
        );
        self.record(RecordBody::TurnEnded {
            turn: running.turn,
            outcome: match outcome {
                Outcome::Completed => TurnOutcome::Completed,
                Outcome::Failed => TurnOutcome::Failed,
                Outcome::Cancelled => TurnOutcome::Cancelled,
                Outcome::Interrupted => TurnOutcome::Interrupted,
            },
            error,
            reason: match outcome {
                Outcome::Failed if running.room.full => Some(EndReason::ContextFull),
                Outcome::Failed if running.gave_up => Some(EndReason::Unavailable),
                _ => None,
            },
            changes: changes.map(Box::new),
        });
        if outcome == Outcome::Completed {
            self.go_on();
        } else if running.kind == Some(TurnKind::Compact) {
            // The model still has to hear of tasks that ended meanwhile
            self.hold_messages();
        } else {
            self.hold_messages();
            // Nor is the model asked again for tasks that ended before this
            self.background.wake = None;
        }
    }

    fn set_model(&mut self, name: &str, effort: Option<&str>, save: bool) -> CommandResult {
        if self.running.is_some() {
            return Err(CommandError::busy());
        }
        // The registry's models, and the one the session started with (a scripted test model, say)
        let Some(model) = self.projector.find(name) else {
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
        self.full = false;
        self.auto = Auto::default();
        if let Some(level) = level {
            self.set_effort(level);
        }
        // A failure only costs the next start its default; the switch stands
        let save_error = save
            .then(|| self.registry.save_choice(model, self.effort_for(model)))
            .and_then(Result::err)
            .map(|e| e.to_string());
        self.record(RecordBody::ModelChanged {
            model: model.name(),
            effort: self.effort_for(model).map(str::to_string),
        });
        if !self.history.is_empty() {
            self.tell_context();
        }
        Ok(Response::ModelSet(ModelSet {
            model: self.model_info(model),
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
        let Some(turn) = self.running.as_ref().map(|running| running.turn) else {
            return;
        };
        self.record(RecordBody::Usage {
            turn,
            model: model.name(),
            usage: delta.into(),
            web_requests,
            agent: None,
        });
    }

    /// A live-only event: no seq
    fn emit(&mut self, event: Event) {
        self.emit_seq(None, event);
    }

    /// Queue an event for every client, and keep a durable one for those that attach later. A client whose queue is
    /// full is dropped: it gets what is queued, then its connection closes, and it can resume from there
    fn emit_seq(&mut self, seq: Option<u64>, event: Event) {
        debug_assert!(seq.is_none() || event.is_durable());
        let envelope = Arc::new(Envelope { seq, event });
        if seq.is_some() {
            self.log.push(envelope.clone());
        }
        self.subscribers.retain(
            |subscriber| match subscriber.events.try_send(envelope.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!("client {} fell behind; dropping it", subscriber.id);
                    false
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            },
        );
    }
}

fn add_row(rows: &mut Vec<UsageRow>, new: UsageRow) {
    match rows.iter_mut().find(|row| row.model == new.model) {
        Some(row) => row.usage.add(new.usage),
        None => rows.push(new),
    }
}

/// The next event of the running agent; never resolves when there is none
async fn next_agent_event(running: &mut Option<Running>) -> Option<AgentEvent> {
    match running {
        Some(running) if !running.waits => running.events.recv().await,
        _ => std::future::pending().await,
    }
}

/// The images of the thread's messages
fn journal_blobs(thread: &ThreadState) -> Option<&thread::store::BlobStore> {
    thread.journal.as_ref().map(Journal::blobs)
}

fn has_image(content: &[UserContent]) -> bool {
    let image = |part: &UserContent| matches!(part, UserContent::Image { .. });
    content.iter().any(image)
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
pub fn key_status(model: &Model) -> KeyStatus {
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

/// What the model is told when an approval waited too long with nobody attached
fn expired_message(waited: Duration) -> String {
    let hours = waited.as_secs() / 3600;
    format!(
        "Denied: this action needs approval and nobody was there to give it for {hours} hours. \
         It was not run. The user can ask for it again."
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
    /// What a client that attached now would get
    Snapshot(oneshot::Sender<Snapshot>),
}

#[cfg(test)]
impl Session {
    fn on_test(&mut self, op: TestOp) {
        match op {
            TestOp::StartTurn(reply) => {
                self.begin_turn(None, self.approval, self.max_requests);
                let (tx, events) = mpsc::unbounded_channel();
                if let Some(running) = &mut self.running {
                    running.events = events;
                }
                let _ = reply.send(tx);
            }
            TestOp::PushHistory(message) => self.history.push(Arc::new(message)),
            TestOp::History(reply) => {
                let history = self.history.iter().map(|m| Message::clone(m));
                let _ = reply.send(history.collect());
            }
            TestOp::System(reply) => {
                let _ = reply.send(self.system());
            }
            TestOp::Usage(reply) => {
                let _ = reply.send((self.usage.clone(), self.web_requests));
            }
            TestOp::Snapshot(reply) => {
                let _ = reply.send(self.snapshot());
            }
            TestOp::State(reply) => {
                let _ = reply.send(self.state());
            }
        }
    }
}

#[cfg(test)]
impl Handle {
    /// Run a test operation in the session and wait for its answer
    pub fn test_op<T>(&self, op: impl FnOnce(oneshot::Sender<T>) -> TestOp) -> T {
        let (reply, answer) = oneshot::channel();
        self.test_send(op(reply));
        answer.blocking_recv().unwrap()
    }

    pub fn test_send(&self, op: TestOp) {
        self.send(Inbox::Test(op)).unwrap();
    }
}

#[cfg(test)]
mod tests;
