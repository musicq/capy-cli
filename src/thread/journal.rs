//! The append-only journal of one thread: `threads/<id>/journal.jsonl`, one JSON record per line (design 3.1–3.5).
//!
//! The record types are this file's own, not the `llm` types with serde attached: the file is a format that must
//! stay readable across versions, while the in-memory types change freely. Images are replaced by references to
//! `blobs/<sha256>` on the way in and read back on the way out.
//!
//! Rules every reader keeps: unknown record types, unknown fields, unknown content parts are skipped, so additive
//! changes keep `format: 1`. A complete line that does not parse as one of the known records stops the open with
//! an error instead of being guessed at.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::store::{BlobStore, ThreadMeta};
use super::{Error, ThreadId, now_ms};
use crate::compact::{self, Trigger, TurnKind};
use crate::llm::{
    self, Api, AssistantContent, AssistantMessage, Message, StopReason, ToolCall, ToolResult,
    UserContent,
};
use crate::prompt::SessionPrompt;
use crate::sandbox::Opening;
use crate::session::{EndReason, UserCommand};
use crate::skills::{Skill, SkillSource};
use crate::tasks::TaskInfo;
use crate::undo::{Change, FileStep};

/// The journal format this capy writes and the highest it reads
pub const FORMAT: u32 = 1;

/// Longest line the journal writes or reads, newline included
pub const MAX_LINE: usize = 8 * 1024 * 1024;

/// The result text for a tool call that was running when capy stopped
pub const INTERRUPTED_TEXT: &str = "Interrupted: capy stopped while this call was running. It may have partly run; check before repeating it.";

/// One line of the journal
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Record {
    /// 0, 1, 2, … per thread; `thread_started` is 0
    pub seq: u64,
    /// Unix milliseconds
    pub ts: u64,
    #[serde(flatten)]
    pub body: RecordBody,
}

/// What a record says. The `type` field of the line is the variant's snake_case name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RecordBody {
    /// Always the first record. Written at the first user message or `!` command, never before. Boxed: it is by far the largest.
    ThreadStarted(Box<ThreadStarted>),
    /// A user message is accepted. `model` is `provider/id`.
    TurnStarted {
        turn: u64,
        model: String,
        #[serde(default)]
        effort: Option<String>,
        /// None: a turn that has a message
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<TurnKind>,
    },
    UserMessage(UserMessage),
    /// The user ran a command themself. The model hears of it in a `user_message` that names its id, and so does an
    /// older capy, which skips this one
    UserCommand(UserCommand),
    /// The conversation before this was replaced for the model. The records before it are still what people see
    Compaction(CompactionRecord),
    /// A message was taken in while a turn ran, and waits. It was sent when a `user_message` names its id
    MessageWaiting(WaitingRecord),
    /// A waiting message was taken back
    MessageTaken {
        id: u64,
    },
    /// A command runs in the background
    TaskStarted(TaskInfo),
    /// It is over. Without this the process went away while it ran
    TaskEnded(TaskInfo),
    /// The same for a sub-agent. Types of their own: an older capy would take it for a command that was lost
    AgentStarted(TaskInfo),
    /// `report`: or the last text it wrote
    AgentEnded {
        #[serde(flatten)]
        task: TaskInfo,
        #[serde(default)]
        report: String,
    },
    /// A model request completed. `request` counts the requests of the turn from 0.
    AssistantMessage {
        turn: u64,
        request: u32,
        message: StoredAssistant,
        /// What the provider counted for this request with its reply: so much of the context window is taken
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_tokens: Option<u64>,
    },
    /// A model request ended, by success, error or cancel. `usage` is this request's delta.
    Usage {
        turn: u64,
        model: String,
        #[serde(default)]
        usage: StoredUsage,
        #[serde(default)]
        web_requests: u64,
        /// The sub-agent that made it. `turn` is the one that started that
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<u64>,
    },
    ToolResult(StoredToolResult),
    /// An approval was answered. `approval_id` is the session's id for it (optional, added in phase 1c)
    Approval {
        turn: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval_id: Option<u64>,
        call_id: String,
        #[serde(default)]
        reason: Option<String>,
        allowed: bool,
        by: ApprovalBy,
    },
    TurnEnded {
        turn: u64,
        outcome: TurnOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<EndReason>,
        /// None: nothing, or it isn't known. Boxed, as it is rare
        #[serde(default, skip_serializing_if = "Option::is_none")]
        changes: Option<Box<Changes>>,
    },
    ModelChanged {
        model: String,
        #[serde(default)]
        effort: Option<String>,
    },
    /// The user opened something in this thread, or closed it again (sandbox.rs)
    Access {
        #[serde(flatten)]
        opening: Opening,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        closed: bool,
    },
    /// The user switched the sandbox in this thread. None: only that they know there is one now
    Sandbox {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
    },
    /// What a file tool or a command did to files (docs/design/undo.md)
    FileStep(FileStep),
    /// An undo is about to bring these files back
    UndoStarted(UndoFiles),
    /// It didn't get to its end. This is as far as it came
    UndoStopped(UndoFiles),
    /// The user took back this turn and what came after it
    TurnsUndone(TurnsUndone),
    /// And put it back
    TurnsRedone(TurnsRedone),
    /// A type this capy doesn't know (written by a newer one). Read and skipped; never written.
    #[serde(other)]
    Unknown,
}

impl RecordBody {
    /// The turn the record belongs to, if any
    #[allow(dead_code, reason = "part of the record API; the tests use it")]
    pub fn turn(&self) -> Option<u64> {
        match self {
            RecordBody::TurnStarted { turn, .. }
            | RecordBody::AssistantMessage { turn, .. }
            | RecordBody::Usage { turn, .. }
            | RecordBody::Approval { turn, .. }
            | RecordBody::TurnEnded { turn, .. } => Some(*turn),
            RecordBody::UserMessage(m) => Some(m.turn),
            RecordBody::ToolResult(r) => Some(r.turn),
            RecordBody::Compaction(c) => Some(c.turn),
            RecordBody::FileStep(step) => Some(step.turn),
            RecordBody::ThreadStarted(_)
            | RecordBody::UserCommand(_)
            | RecordBody::UndoStarted(_)
            | RecordBody::UndoStopped(_)
            | RecordBody::TurnsUndone(_)
            | RecordBody::TurnsRedone(_)
            | RecordBody::ModelChanged { .. }
            | RecordBody::MessageWaiting(_)
            | RecordBody::MessageTaken { .. }
            | RecordBody::TaskStarted(_)
            | RecordBody::TaskEnded(_)
            | RecordBody::AgentStarted(_)
            | RecordBody::AgentEnded { .. }
            | RecordBody::Access { .. }
            | RecordBody::Sandbox { .. }
            | RecordBody::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadStarted {
    pub format: u32,
    pub id: ThreadId,
    pub capy_version: String,
    /// The launch directory, canonical. Fixed for the thread.
    pub workspace_root: PathBuf,
    /// Git top level, or the workspace root. Groups threads in listings.
    pub project_dir: PathBuf,
    /// The frozen session snapshot, so a resumed thread renders the same system prompt
    pub prompt: SessionPrompt,
    #[serde(default)]
    pub skills: Vec<SkillRecord>,
    /// The capy that wrote it knows the sandbox. False in threads from before
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sandbox: bool,
}

impl ThreadStarted {
    pub fn new(id: ThreadId, prompt: &SessionPrompt, skills: &[Skill]) -> Self {
        Self {
            format: FORMAT,
            id,
            capy_version: crate::proto::VERSION.to_string(),
            workspace_root: prompt.workspace_root().to_path_buf(),
            project_dir: prompt.history_dir(),
            prompt: prompt.clone(),
            skills: skills.iter().map(SkillRecord::from).collect(),
            sandbox: true,
        }
    }
}

/// A skill of the frozen catalog: what the prompt section and `/skill` need
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillRecord {
    pub name: String,
    pub description: String,
    pub source: SkillSource,
    pub path: PathBuf,
    pub dir: PathBuf,
}

impl SkillRecord {
    /// Back to a skill of the catalog. What it shadowed is not kept: only the winner matters after the start
    pub fn to_skill(&self) -> Skill {
        Skill {
            name: self.name.clone(),
            description: self.description.clone(),
            source: self.source.clone(),
            path: self.path.clone(),
            dir: self.dir.clone(),
            shadowed: Vec::new(),
        }
    }
}

impl From<&Skill> for SkillRecord {
    fn from(skill: &Skill) -> Self {
        Self {
            name: skill.name.clone(),
            description: skill.description.clone(),
            source: skill.source.clone(),
            path: skill.path.clone(),
            dir: skill.dir.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserMessage {
    pub turn: u64,
    /// Lets a client re-send after a reconnect without a double send
    #[serde(default)]
    pub client_msg_id: Option<String>,
    /// What the screen shows (a `/skill` invocation, not its expansion)
    pub shown: String,
    /// What the model gets
    pub content: Vec<UserPart>,
    /// The `message_waiting` it was before
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<u64>,
    /// capy itself says how these tasks ended
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<u64>,
    /// Or what the user ran themself: the ids of the `user_command` records
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
    /// capy itself says something else, such as what the user opened
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_capy: bool,
    /// It is only there for a capy that doesn't know `turns_undone`, and tells the model of it. Nothing else reads it
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub note: bool,
}

/// All records before this one that belong to this turn or a later one don't count for the conversation any more
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnsUndone {
    pub turn: u64,
    /// The beginning of the message, for the line on the screen
    #[serde(default)]
    pub shown: String,
    /// The question that was answered with yes. The same answer again does nothing
    #[serde(default)]
    pub token: String,
    #[serde(flatten)]
    pub did: Did,
    /// What it did to them, as a step like others
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Change>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UndoFiles {
    #[serde(default)]
    pub files: Vec<Change>,
}

/// `undone`: the seq of the `turns_undone` that doesn't count any more
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnsRedone {
    pub undone: u64,
    #[serde(default)]
    pub shown: String,
    #[serde(flatten)]
    pub did: Did,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Change>,
}

/// What an undo did to the files
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Did {
    /// Files that are as they were
    pub back: usize,
    /// Files that are gone
    pub gone: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stays: Vec<Stays>,
}

/// A file that an undo leaves as it is
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stays {
    /// As it is shown: relative to the project if it is in it
    pub path: String,
    /// For the user
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionRecord {
    pub turn: u64,
    pub trigger: Trigger,
    /// Which model wrote the summary, `provider/id`
    pub model: String,
    #[serde(default)]
    pub focus: Option<String>,
    /// The part people read
    pub summary: String,
    /// The checkpoint exactly as the model gets it, whatever a later capy would make of it
    pub content: Vec<UserPart>,
    /// So many messages before this record are still sent as they are, after the checkpoint
    #[serde(default)]
    pub keep: usize,
    pub tokens_before: u64,
    /// An estimate
    pub tokens_after: u64,
}

/// A message as the user sent it, before anything is expanded
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitingRecord {
    pub id: u64,
    pub mode: crate::session::WaitMode,
    #[serde(default)]
    pub client_msg_id: Option<String>,
    pub text: String,
    #[serde(default = "yes")]
    pub expand_skills: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<UserPart>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UserPart {
    Text {
        text: String,
    },
    Image {
        mime: String,
        /// sha256 of the image bytes, the name of the file in `blobs/`
        blob: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
    },
    #[serde(other)]
    Unknown,
}

/// A whole model reply: thinking with its signature, text, tool calls and opaque blocks, in order
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredAssistant {
    pub content: Vec<AssistantPart>,
    /// `end_turn`, `tool_use`, `max_tokens`, `refusal`, or the provider's raw value
    pub stop: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantPart {
    Text {
        text: String,
    },
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    /// A protocol-specific block only that protocol's adapter sends back. `api` is `anthropic` or `openai`.
    Opaque {
        api: String,
        block: Value,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StoredUsage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl From<llm::Usage> for StoredUsage {
    fn from(u: llm::Usage) -> Self {
        Self {
            input: u.input,
            output: u.output,
            cache_read: u.cache_read,
            cache_write: u.cache_write,
        }
    }
}

impl From<StoredUsage> for llm::Usage {
    fn from(u: StoredUsage) -> Self {
        Self {
            input: u.input,
            output: u.output,
            cache_read: u.cache_read,
            cache_write: u.cache_write,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredToolResult {
    pub turn: u64,
    pub call_id: String,
    pub content: String,
    pub is_error: bool,
    /// Images that came back with the result (MCP)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<BlobImage>,
    /// Set when capy made the result up instead of running the tool
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synthetic: Option<Synthetic>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobImage {
    pub mime: String,
    pub blob: String,
}

/// Why a tool result was made up rather than produced by the tool
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Synthetic {
    /// capy stopped while the call ran (journal repair)
    Interrupted,
    /// The user cancelled the turn
    Cancelled,
    /// The approval was denied
    Denied,
    /// Not run because an earlier call of the same reply was denied
    Skipped,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalBy {
    Client,
    Policy,
    #[serde(other)]
    Other,
}

/// What a turn did to the files, and only capy: not what the user or git changed meanwhile
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changes {
    pub files: usize,
    /// Lines. A file that isn't text, or is too large, has none
    pub added: u64,
    pub removed: u64,
    /// There may be more: something couldn't be recorded
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub at_least: bool,
    /// The last command after the last change that tests or builds something
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<Checked>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checked {
    /// The part that tests or builds, as it was typed, shortened
    pub command: String,
    /// None: it still runs, or its exit code doesn't say it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    /// In the background, when the turn ended
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub running: bool,
    /// It changed or removed files that were there before it, so what it said may be about those. New files don't count
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed_files: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
    #[serde(other)]
    Other,
}

// ---- conversions between the journal and the llm types ----

fn stop_name(stop: &StopReason) -> String {
    match stop {
        StopReason::EndTurn => "end_turn".into(),
        StopReason::ToolUse => "tool_use".into(),
        StopReason::MaxTokens => "max_tokens".into(),
        StopReason::Refusal => "refusal".into(),
        StopReason::ContextFull => llm::CONTEXT_FULL.into(),
        StopReason::Other(raw) => raw.clone(),
    }
}

fn stop_from_name(name: &str) -> StopReason {
    match name {
        "end_turn" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "refusal" => StopReason::Refusal,
        llm::CONTEXT_FULL => StopReason::ContextFull,
        other => StopReason::Other(other.to_string()),
    }
}

fn api_name(api: Api) -> &'static str {
    match api {
        Api::AnthropicMessages => "anthropic",
        Api::OpenAiCompletions => "openai",
        Api::Scripted => "scripted",
    }
}

impl From<&AssistantMessage> for StoredAssistant {
    fn from(message: &AssistantMessage) -> Self {
        let content = message
            .content
            .iter()
            .map(|block| match block {
                AssistantContent::Text(text) => AssistantPart::Text { text: text.clone() },
                AssistantContent::Thinking { text, signature } => AssistantPart::Thinking {
                    text: text.clone(),
                    signature: signature.clone(),
                },
                AssistantContent::ToolCall(call) => AssistantPart::ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                },
                AssistantContent::Opaque { api, block } => AssistantPart::Opaque {
                    api: api_name(*api).to_string(),
                    block: block.clone(),
                },
            })
            .collect();
        Self {
            content,
            stop: stop_name(&message.stop),
        }
    }
}

impl StoredAssistant {
    /// Back to the llm type. Unknown parts and opaque blocks of an unknown API are dropped.
    pub fn to_message(&self) -> AssistantMessage {
        let content = self
            .content
            .iter()
            .filter_map(|part| match part {
                AssistantPart::Text { text } => Some(AssistantContent::Text(text.clone())),
                AssistantPart::Thinking { text, signature } => Some(AssistantContent::Thinking {
                    text: text.clone(),
                    signature: signature.clone(),
                }),
                AssistantPart::ToolCall {
                    id,
                    name,
                    arguments,
                } => Some(AssistantContent::ToolCall(ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                })),
                AssistantPart::Opaque { api, block } => {
                    serde_json::from_value::<Api>(Value::String(api.clone()))
                        .ok()
                        .map(|api| AssistantContent::Opaque {
                            api,
                            block: block.clone(),
                        })
                }
                AssistantPart::Unknown => None,
            })
            .collect();
        AssistantMessage {
            content,
            stop: stop_from_name(&self.stop),
        }
    }

    /// Ids of the tool calls in this reply, in order
    pub fn call_ids(&self) -> impl Iterator<Item = &str> {
        self.content.iter().filter_map(|part| match part {
            AssistantPart::ToolCall { id, .. } => Some(id.as_str()),
            _ => None,
        })
    }
}

/// Decode a base64 image for the blob store, with its size when the header says it
fn decode_image(data: &str) -> io::Result<(Vec<u8>, Option<u32>, Option<u32>)> {
    let bytes = BASE64
        .decode(data.as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("image data: {e}")))?;
    let size = image::ImageReader::new(io::Cursor::new(&bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok());
    Ok((bytes, size.map(|s| s.0), size.map(|s| s.1)))
}

/// A blob back as base64, or None when it is missing or unreadable
pub(crate) fn load_image(blobs: &BlobStore, blob: &str) -> Option<String> {
    blobs.get(blob).map(|bytes| BASE64.encode(bytes))
}

fn missing_image(blob: &str) -> String {
    let short = blob.get(..12).unwrap_or(blob);
    format!("[image not available: blob {short} is missing]")
}

/// Rebuild a user message's content for the model
fn user_content(parts: &[UserPart], blobs: &BlobStore) -> Vec<UserContent> {
    let mut content: Vec<UserContent> = parts
        .iter()
        .filter_map(|part| match part {
            UserPart::Text { text } => Some(UserContent::Text(text.clone())),
            UserPart::Image { mime, blob, .. } => Some(match load_image(blobs, blob) {
                Some(data) => UserContent::Image {
                    mime: mime.clone(),
                    data,
                },
                None => UserContent::Text(missing_image(blob)),
            }),
            UserPart::Unknown => None,
        })
        .collect();
    if content.is_empty() {
        content.push(UserContent::Text(String::new()));
    }
    content
}

fn tool_result(stored: &StoredToolResult, blobs: &BlobStore) -> ToolResult {
    let mut content = stored.content.clone();
    let mut images = Vec::new();
    for image in &stored.images {
        match load_image(blobs, &image.blob) {
            Some(data) => images.push(llm::Image {
                mime: image.mime.clone(),
                data,
            }),
            None => {
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(&missing_image(&image.blob));
            }
        }
    }
    ToolResult {
        call_id: stored.call_id.clone(),
        content,
        is_error: stored.is_error,
        images,
    }
}

/// The conversation as the model gets it, rebuilt from the records in order.
///
/// The result is always a valid request history: a tool call that never got a result (which only a bug or a
/// repair that could not write leaves behind) gets an in-memory "interrupted" result before the next message,
/// and a result whose call is not pending is left out. It begins with the last compaction, if there was one. What the
/// user took back is not in it.
pub fn rebuild_history(records: &[Record], blobs: &BlobStore) -> Vec<Arc<Message>> {
    fn close_pending(history: &mut Vec<Arc<Message>>, pending: &mut Vec<String>) {
        for call_id in pending.drain(..) {
            history.push(Arc::new(Message::ToolResult(ToolResult {
                call_id,
                content: INTERRUPTED_TEXT.to_string(),
                is_error: true,
                images: Vec::new(),
            })));
        }
    }

    let mut history = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    let counting = counting(records);
    let records = records.iter().zip(counting).filter(|(_, counts)| *counts);
    for (record, _) in records {
        match &record.body {
            RecordBody::UserMessage(message) => {
                close_pending(&mut history, &mut pending);
                history.push(Arc::new(Message::User(user_content(
                    &message.content,
                    blobs,
                ))));
            }
            RecordBody::AssistantMessage { message, .. } => {
                close_pending(&mut history, &mut pending);
                pending = message.call_ids().map(str::to_string).collect();
                history.push(Arc::new(Message::Assistant(message.to_message())));
            }
            RecordBody::ToolResult(result) => {
                if let Some(at) = pending.iter().position(|id| *id == result.call_id) {
                    pending.remove(at);
                    history.push(Arc::new(Message::ToolResult(tool_result(result, blobs))));
                }
            }
            RecordBody::Compaction(compaction) => {
                close_pending(&mut history, &mut pending);
                let checkpoint = user_content(&compaction.content, blobs);
                history = compact::apply(&history, checkpoint, compaction.keep);
            }
            _ => {}
        }
    }
    // A turn still running keeps its open calls: their results come next
    history
}

/// The undos that count
#[derive(Debug, Clone, Default)]
pub struct Undone {
    /// By their seq, with the turn each begins at
    live: Vec<(u64, u64)>,
    /// The seq of the last `turn_started`
    last_start: Option<u64>,
}

impl Undone {
    pub fn of<'a>(records: impl IntoIterator<Item = &'a Record>) -> Self {
        let mut undone = Self::default();
        for record in records {
            undone.see(record);
        }
        undone
    }

    /// Fold in the next record
    pub fn see(&mut self, record: &Record) {
        match &record.body {
            RecordBody::TurnStarted { .. } => self.last_start = Some(record.seq),
            RecordBody::TurnsUndone(undone) => self.live.push((record.seq, undone.turn)),
            RecordBody::TurnsRedone(redone) => self.live.retain(|(seq, _)| *seq != redone.undone),
            _ => {}
        }
    }

    /// Whether a record with this seq that belongs to this turn was taken back
    pub fn has(&self, turn: u64, seq: u64) -> bool {
        let mut live = self.live.iter();
        live.any(|&(at, from)| turn >= from && seq < at)
    }

    /// The last undo
    pub fn last(&self) -> Option<u64> {
        self.live.last().map(|&(seq, _)| seq)
    }

    /// The one that `/redo` puts back: the last, as long as nothing was said since
    pub fn redoable(&self) -> Option<u64> {
        self.last().filter(|&seq| self.last_start < Some(seq))
    }
}

/// The turn that each record belongs to. A task belongs to the turn it was started in
pub fn turns(records: &[Record]) -> Vec<Option<u64>> {
    let mut current = None;
    let mut tasks = std::collections::HashMap::new();
    let turn = |record: &Record| {
        if let RecordBody::TurnStarted { turn, .. } = record.body {
            current = Some(turn);
        }
        match &record.body {
            RecordBody::TaskStarted(task) | RecordBody::AgentStarted(task) => {
                tasks.insert(task.id, current);
                current
            }
            RecordBody::TaskEnded(task) | RecordBody::AgentEnded { task, .. } => {
                tasks.get(&task.id).copied().flatten()
            }
            body => body.turn(),
        }
    };
    records.iter().map(turn).collect()
}

/// Whether each record counts for the conversation: it wasn't taken back, and isn't a note for older versions
pub fn counting(records: &[Record]) -> Vec<bool> {
    let undone = Undone::of(records);
    let counts = |(record, turn): (&Record, Option<u64>)| {
        let note = matches!(&record.body, RecordBody::UserMessage(message) if message.note);
        !note && !turn.is_some_and(|turn| undone.has(turn, record.seq))
    };
    records.iter().zip(turns(records)).map(counts).collect()
}

/// First line of the first user message, cut to 80 characters
pub fn title_from(shown: &str) -> String {
    let line = shown
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut title: String = line.chars().take(80).collect();
    if line.chars().count() > 80 {
        title.pop();
        title.push('…');
    }
    title
}

// ---- reading ----

impl Record {
    /// Parse one line (without its newline). `Ok(None)`: not JSON at all, the sign of a torn write.
    /// `Err`: valid JSON that is not a valid record.
    pub fn parse(line: &[u8]) -> Result<Option<Record>, String> {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            return Ok(None);
        };
        let seq = value.get("seq").and_then(Value::as_u64);
        let ts = value.get("ts").and_then(Value::as_u64);
        let (Some(seq), Some(ts)) = (seq, ts) else {
            return Err("a line without seq or ts".into());
        };
        if !value.get("type").is_some_and(Value::is_string) {
            return Err(format!("record {seq} has no type"));
        }
        let body = RecordBody::deserialize(value).map_err(|e| format!("record {seq}: {e}"))?;
        Ok(Some(Record { seq, ts, body }))
    }
}

/// What reading a journal file found
#[derive(Debug, Default)]
pub(crate) struct ReadOutcome {
    pub records: Vec<Record>,
    /// Bytes of the file up to the end of the last good line
    pub good_len: u64,
    /// Set when the file goes on past `good_len`: a torn last line, or garbage
    pub bad_tail: bool,
}

/// Read every good line. Stops at the first line that is not JSON, has no newline or is over the limit.
pub(crate) fn read_records(path: &Path) -> Result<ReadOutcome, Error> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut outcome = ReadOutcome::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = (&mut reader)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        if line.last() != Some(&b'\n') {
            // A write that never finished, or a line over the limit: everything from here is dropped
            outcome.bad_tail = true;
            break;
        }
        let text = &line[..line.len() - 1];
        if text.iter().all(u8::is_ascii_whitespace) {
            outcome.good_len += n as u64;
            continue;
        }
        match Record::parse(text) {
            Ok(Some(record)) => {
                outcome.records.push(record);
                outcome.good_len += n as u64;
            }
            Ok(None) => {
                outcome.bad_tail = true;
                break;
            }
            Err(detail) => {
                return Err(Error::Corrupt {
                    path: path.to_path_buf(),
                    detail,
                });
            }
        }
    }
    Ok(outcome)
}

/// Check the records begin a thread this capy can read, and return its start
pub(crate) fn check_start(path: &Path, records: &[Record]) -> Result<ThreadStarted, Error> {
    match records.first().map(|r| &r.body) {
        Some(RecordBody::ThreadStarted(started)) => {
            if started.format > FORMAT {
                return Err(Error::NewerFormat {
                    found: started.format,
                    known: FORMAT,
                });
            }
            Ok((**started).clone())
        }
        Some(_) => Err(Error::Corrupt {
            path: path.to_path_buf(),
            detail: "it does not begin with thread_started".into(),
        }),
        None => Err(Error::Corrupt {
            path: path.to_path_buf(),
            detail: "it is empty".into(),
        }),
    }
}

// ---- writing ----

/// The writer of one thread's journal. Only the lock holder has one (see `ThreadStore::create` and `open`).
///
/// Write-ahead: append a record, then emit the matching event. Each record is one `write_all` of one line on a
/// file opened with `O_APPEND`. `sync_data` runs at `turn_ended`, on `sync` and on drop; `meta.json` is rewritten
/// at the first user message, at `turn_ended` and at `model_changed`.
///
/// With `persist = false` there is no file: records get their seq and are returned, nothing is written.
#[derive(Debug)]
pub struct Journal {
    id: ThreadId,
    /// None when the thread is not persisted
    file: Option<File>,
    #[allow(dead_code, reason = "read by path(), which the tests use")]
    path: PathBuf,
    /// Length of the file after the last complete record; a failed write is cut back to it
    len: u64,
    next_seq: u64,
    blobs: BlobStore,
    meta: ThreadMeta,
    meta_path: Option<PathBuf>,
    /// meta.json has been written at least once by this writer
    meta_written: bool,
    /// Every record, when there is no file to read them from
    kept: Vec<Record>,
}

impl Journal {
    /// A writer appending to `file` (None: not persisted) whose next record is `next_seq`
    pub(crate) fn new(
        id: ThreadId,
        file: Option<File>,
        path: PathBuf,
        next_seq: u64,
        blobs: BlobStore,
        meta: ThreadMeta,
        meta_path: Option<PathBuf>,
    ) -> io::Result<Self> {
        let len = match &file {
            Some(file) => file.metadata()?.len(),
            None => 0,
        };
        Ok(Self {
            id,
            file,
            path,
            len,
            next_seq,
            blobs,
            meta,
            meta_path,
            meta_written: false,
            kept: Vec::new(),
        })
    }

    /// The seq the next record gets; the last written one is `next_seq() - 1`
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// False with `persist = false`
    pub fn is_persistent(&self) -> bool {
        self.file.is_some()
    }

    /// The summary `meta.json` gets, kept up to date with every record
    #[cfg(test)]
    pub fn meta(&self) -> &ThreadMeta {
        &self.meta
    }

    pub fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    /// Append one record and return it as written. Fails without writing anything (and without using up a seq)
    /// when the line would be over `MAX_LINE` or the write fails. The one error after a successful write is a
    /// failed `sync_data` at `turn_ended`: the record is then in the file but maybe not on the disk.
    pub fn append(&mut self, body: RecordBody) -> Result<Record, Error> {
        let mut written = self.append_all(vec![body])?;
        written
            .pop()
            .ok_or_else(|| Error::Misuse("nothing was written".into()))
    }

    /// The same for records that belong together, with one write
    pub fn append_all(&mut self, bodies: Vec<RecordBody>) -> Result<Vec<Record>, Error> {
        let mut lines = Vec::new();
        let mut records = Vec::with_capacity(bodies.len());
        for (seq, body) in (self.next_seq..).zip(bodies) {
            if matches!(body, RecordBody::Unknown) {
                return Err(Error::Misuse("an unknown record cannot be written".into()));
            }
            let ts = now_ms();
            let record = Record { seq, ts, body };
            let mut line = serde_json::to_vec(&record).map_err(io::Error::other)?;
            line.push(b'\n');
            if line.len() > MAX_LINE {
                return Err(Error::TooLarge { bytes: line.len() });
            }
            lines.append(&mut line);
            records.push(record);
        }
        if let Some(file) = &mut self.file {
            if let Err(e) = file.write_all(&lines) {
                // A partial line would glue itself to the next record; cut it off
                let _ = file.set_len(self.len);
                return Err(e.into());
            }
            self.len += lines.len() as u64;
        } else {
            self.kept.extend(records.iter().cloned());
        }
        self.next_seq += records.len() as u64;
        for record in &records {
            self.written(record)?;
        }
        Ok(records)
    }

    fn written(&mut self, record: &Record) -> Result<(), Error> {
        let first_message = !self.meta_written && matches!(record.body, RecordBody::UserMessage(_));
        self.meta.apply(record);
        // meta.json is a cache that listings rebuild from the journal when it is missing or behind, so failing to
        // write it does not fail the append
        match &record.body {
            RecordBody::TurnEnded { .. } => {
                let _ = self.write_meta();
                self.sync()?;
            }
            RecordBody::ModelChanged { .. } => {
                let _ = self.write_meta();
            }
            RecordBody::UndoStarted(_)
            | RecordBody::TurnsUndone(_)
            | RecordBody::TurnsRedone(_) => self.sync()?,
            RecordBody::UserMessage(_) if first_message => {
                let _ = self.write_meta();
            }
            _ => {}
        }
        Ok(())
    }

    /// Every record so far
    pub fn records(&self) -> Result<Vec<Record>, Error> {
        match self.file {
            Some(_) => Ok(read_records(&self.path)?.records),
            None => Ok(self.kept.clone()),
        }
    }

    /// Turns were taken back or put back: count them again
    pub fn recount(&mut self, records: &[Record]) {
        self.meta.recount(records);
        let _ = self.write_meta();
    }

    /// `user_message` with this content, its images moved to the blob store
    pub fn user_message(
        &mut self,
        mut message: UserMessage,
        content: &[UserContent],
    ) -> Result<Record, Error> {
        message.content = self.parts(content)?;
        self.append(RecordBody::UserMessage(message))
    }

    /// `compaction` with this checkpoint, its images moved to the blob store
    pub fn compaction(
        &mut self,
        mut record: CompactionRecord,
        checkpoint: &[UserContent],
    ) -> Result<Record, Error> {
        record.content = self.parts(checkpoint)?;
        self.append(RecordBody::Compaction(record))
    }

    /// `message_waiting` with these images, moved to the blob store
    pub fn message_waiting(
        &mut self,
        mut message: WaitingRecord,
        images: &[UserContent],
    ) -> Result<Record, Error> {
        message.images = self.parts(images)?;
        self.append(RecordBody::MessageWaiting(message))
    }

    fn parts(&self, content: &[UserContent]) -> Result<Vec<UserPart>, Error> {
        let mut parts = Vec::with_capacity(content.len());
        for part in content {
            parts.push(match part {
                UserContent::Text(text) => UserPart::Text { text: text.clone() },
                UserContent::Image { mime, data } => {
                    let (bytes, width, height) = decode_image(data)?;
                    UserPart::Image {
                        mime: mime.clone(),
                        blob: self.blobs.put(&bytes)?,
                        width,
                        height,
                    }
                }
            });
        }
        Ok(parts)
    }

    /// `assistant_message` for a completed request
    pub fn assistant_message(
        &mut self,
        turn: u64,
        request: u32,
        message: &AssistantMessage,
        context_tokens: Option<u64>,
    ) -> Result<Record, Error> {
        self.append(RecordBody::AssistantMessage {
            turn,
            request,
            message: message.into(),
            context_tokens,
        })
    }

    /// `tool_result`, with images moved to the blob store
    pub fn tool_result(
        &mut self,
        turn: u64,
        result: &ToolResult,
        synthetic: Option<Synthetic>,
    ) -> Result<Record, Error> {
        let mut images = Vec::with_capacity(result.images.len());
        for image in &result.images {
            let (bytes, _, _) = decode_image(&image.data)?;
            images.push(BlobImage {
                mime: image.mime.clone(),
                blob: self.blobs.put(&bytes)?,
            });
        }
        self.append(RecordBody::ToolResult(StoredToolResult {
            turn,
            call_id: result.call_id.clone(),
            content: result.content.clone(),
            is_error: result.is_error,
            images,
            synthetic,
        }))
    }

    /// `usage` for one request
    #[allow(
        dead_code,
        reason = "the session appends the record itself; the tests use this"
    )]
    pub fn usage(
        &mut self,
        turn: u64,
        model: &str,
        usage: llm::Usage,
        web_requests: u64,
    ) -> Result<Record, Error> {
        self.append(RecordBody::Usage {
            turn,
            model: model.to_string(),
            usage: usage.into(),
            web_requests,
            agent: None,
        })
    }

    /// Flush to the disk (`sync_data`). Called at `turn_ended`; call it before a handover `exec` and on exit.
    pub fn sync(&mut self) -> io::Result<()> {
        match &self.file {
            Some(file) => file.sync_data(),
            None => Ok(()),
        }
    }

    /// Rewrite `meta.json` from the records seen so far
    pub fn write_meta(&mut self) -> io::Result<()> {
        self.meta_written = true;
        match &self.meta_path {
            Some(path) => self.meta.write(path),
            None => Ok(()),
        }
    }

    /// The journal file (also with `persist = false`, where it is never created)
    #[allow(dead_code, reason = "the tests use it")]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A writer without a file: records get their seq and are returned, and are only kept in memory. For a thread that
    /// is not persisted (`persist = false`, no capy home, tests).
    pub fn detached(id: ThreadId, meta: ThreadMeta, next_seq: u64) -> Self {
        Self {
            id,
            file: None,
            path: PathBuf::new(),
            len: 0,
            next_seq,
            blobs: BlobStore::new(None),
            meta,
            meta_path: None,
            meta_written: false,
            kept: Vec::new(),
        }
    }

    /// The same to carry on after a write failed
    pub fn detach(&self) -> Self {
        let mut journal = Self::detached(self.id, self.meta.clone(), self.next_seq);
        journal.blobs = self.blobs.in_memory();
        journal.kept = self.records().unwrap_or_default();
        journal
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        let _ = self.sync();
    }
}

/// Unfinished business of the last turn: the turn number and its tool calls without a result
pub(crate) fn open_turn(records: &[Record]) -> Option<(u64, Vec<String>)> {
    let last = records
        .iter()
        .filter_map(|r| match r.body {
            RecordBody::TurnStarted { turn, .. } => Some(turn),
            _ => None,
        })
        .max()?;
    let ended = records
        .iter()
        .any(|r| matches!(r.body, RecordBody::TurnEnded { turn, .. } if turn == last));
    if ended {
        return None;
    }
    let mut calls: Vec<String> = Vec::new();
    let mut answered: HashSet<&str> = HashSet::new();
    for record in records {
        match &record.body {
            RecordBody::AssistantMessage { turn, message, .. } if *turn == last => {
                calls.extend(message.call_ids().map(str::to_string));
            }
            RecordBody::ToolResult(result) if result.turn == last => {
                answered.insert(&result.call_id);
            }
            _ => {}
        }
    }
    calls.retain(|id| !answered.contains(id.as_str()));
    Some((last, calls))
}

/// Model, effort, usage totals and the next turn number, from the records
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    /// `provider/id` of the latest `turn_started` or `model_changed`
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Token totals per `provider/id`
    pub usage: BTreeMap<String, llm::Usage>,
    pub web_requests: u64,
    /// The number the next turn gets (turns count from 1)
    pub next_turn: u64,
}

pub(crate) fn totals(records: &[Record]) -> Totals {
    let mut totals = Totals {
        next_turn: 1,
        ..Totals::default()
    };
    for record in records {
        match &record.body {
            RecordBody::TurnStarted {
                turn,
                model,
                effort,
                ..
            } => {
                totals.model = Some(model.clone());
                totals.effort = effort.clone();
                totals.next_turn = totals.next_turn.max(turn + 1);
            }
            RecordBody::ModelChanged { model, effort } => {
                totals.model = Some(model.clone());
                totals.effort = effort.clone();
            }
            RecordBody::Usage {
                model,
                usage,
                web_requests,
                ..
            } => {
                totals
                    .usage
                    .entry(model.clone())
                    .or_default()
                    .add((*usage).into());
                totals.web_requests += web_requests;
            }
            _ => {}
        }
    }
    totals
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(record: &Record) -> String {
        serde_json::to_string(record).unwrap()
    }

    /// A capy from before `changes` reads the end of such a turn, and this one what that wrote
    #[test]
    fn an_older_capy_reads_a_turn_with_changes() {
        #[derive(Deserialize)]
        struct Old {
            #[serde(rename = "type")]
            kind: String,
            turn: u64,
            outcome: TurnOutcome,
            #[serde(default)]
            error: Option<String>,
        }
        let mut body = RecordBody::TurnEnded {
            turn: 3,
            outcome: TurnOutcome::Completed,
            error: None,
            reason: None,
            changes: Some(Box::new(Changes {
                files: 3,
                added: 42,
                removed: 7,
                check: Some(Checked {
                    command: "cargo test".into(),
                    ok: Some(true),
                    running: false,
                    changed_files: true,
                }),
                ..Changes::default()
            })),
        };
        let text = serde_json::to_string(&body).unwrap();
        let old: Old = serde_json::from_str(&text).unwrap();
        assert_eq!((old.kind.as_str(), old.turn), ("turn_ended", 3));
        assert_eq!((old.outcome, old.error), (TurnOutcome::Completed, None));
        assert_eq!(serde_json::from_str::<RecordBody>(&text).unwrap(), body);
        let RecordBody::TurnEnded { changes, .. } = &mut body else {
            unreachable!()
        };
        *changes = None;
        let old = r#"{"type":"turn_ended","turn":3,"outcome":"completed"}"#;
        assert_eq!(serde_json::to_string(&body).unwrap(), old);
        assert_eq!(serde_json::from_str::<RecordBody>(old).unwrap(), body);
    }

    #[test]
    fn records_have_seq_ts_and_type_on_one_line() {
        let record = Record {
            seq: 3,
            ts: 1_700_000_000_000,
            body: RecordBody::TurnEnded {
                reason: None,
                turn: 2,
                outcome: TurnOutcome::Completed,
                error: None,
                changes: None,
            },
        };
        let text = line(&record);
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({"seq":3,"ts":1_700_000_000_000u64,"type":"turn_ended","turn":2,"outcome":"completed"})
        );
        assert_eq!(Record::parse(text.as_bytes()).unwrap().unwrap(), record);
    }

    #[test]
    fn unknown_types_fields_and_parts_are_skipped() {
        let record = Record::parse(br#"{"seq":5,"ts":1,"type":"daydream","summary":"x"}"#)
            .unwrap()
            .unwrap();
        assert_eq!(record.body, RecordBody::Unknown);

        let record = Record::parse(
            br#"{"seq":6,"ts":1,"type":"turn_ended","turn":1,"outcome":"exploded","new_field":[1]}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            record.body,
            RecordBody::TurnEnded {
                reason: None,
                turn: 1,
                outcome: TurnOutcome::Other,
                error: None,
                changes: None,
            }
        );

        let record = Record::parse(
            br#"{"seq":7,"ts":1,"type":"assistant_message","turn":1,"request":0,
                 "message":{"content":[{"type":"text","text":"hi"},{"type":"hologram","x":1},
                                       {"type":"opaque","api":"gemini","block":{}}],"stop":"end_turn"}}"#,
        )
        .unwrap()
        .unwrap();
        let RecordBody::AssistantMessage { message, .. } = record.body else {
            panic!()
        };
        let back = message.to_message();
        assert_eq!(back.text(), "hi");
        assert_eq!(back.content.len(), 1);
    }

    #[test]
    fn not_json_is_torn_but_a_bad_known_record_is_an_error() {
        assert_eq!(
            Record::parse(br#"{"seq":1,"ts":1,"type":"turn_"#).unwrap(),
            None
        );
        assert!(Record::parse(br#"{"seq":1,"ts":1,"type":"turn_ended"}"#).is_err());
        assert!(Record::parse(br#"{"ts":1,"type":"turn_ended"}"#).is_err());
        assert!(Record::parse(br#"[1,2]"#).is_err());
    }

    #[test]
    fn assistant_messages_round_trip_with_thinking_signatures_and_opaque_blocks() {
        let message = AssistantMessage {
            content: vec![
                AssistantContent::Thinking {
                    text: "hmm".into(),
                    signature: Some("sig==".into()),
                },
                AssistantContent::Thinking {
                    text: "deepseek".into(),
                    signature: None,
                },
                AssistantContent::Text("Let me look.".into()),
                AssistantContent::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "src/main.rs"}),
                }),
                AssistantContent::ToolCall(ToolCall {
                    id: "call_2".into(),
                    name: "bash".into(),
                    arguments: Value::String("not json {".into()),
                }),
                AssistantContent::Opaque {
                    api: Api::AnthropicMessages,
                    block: json!({"type": "redacted_thinking", "data": "abc"}),
                },
            ],
            stop: StopReason::ToolUse,
        };
        let stored = StoredAssistant::from(&message);
        let text = serde_json::to_string(&stored).unwrap();
        let back: StoredAssistant = serde_json::from_str(&text).unwrap();
        assert_eq!(back, stored);
        let back = back.to_message();
        assert_eq!(format!("{back:?}"), format!("{message:?}"));

        for stop in [
            StopReason::EndTurn,
            StopReason::MaxTokens,
            StopReason::Refusal,
            StopReason::ContextFull,
            StopReason::Other("pause_turn".into()),
        ] {
            assert_eq!(stop_from_name(&stop_name(&stop)), stop);
        }
    }

    #[test]
    fn titles_are_the_first_line_cut_to_80_characters() {
        assert_eq!(title_from("\n  fix the test  \nmore"), "fix the test");
        let long = "é".repeat(100);
        let title = title_from(&long);
        assert_eq!(title.chars().count(), 80);
        assert!(title.ends_with('…'));
        assert_eq!(title_from(&"a".repeat(80)), "a".repeat(80));
        assert_eq!(title_from(""), "");
    }
}
