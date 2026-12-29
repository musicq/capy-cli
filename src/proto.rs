//! The wire format between a client and the process that hosts a thread (docs/design/daemon.md, section 4).
//!
//! JSON Lines over a byte stream: a Unix socket, or an in-memory pipe when both ends are in one process. The first
//! line in each direction is the handshake: the client's `hello`, answered with `welcome` or `incompatible`. After
//! that the client sends requests `{"id":7,"method":"ping","params":{}}` and the daemon sends replies
//! `{"id":7,"result":{}}` or `{"id":7,"error":{"code","message"}}` and events `{"event":"reply","seq":41,"data":{…}}`.
//!
//! Compatibility (section 4.3): both sides ignore fields, events and whole messages they don't know, and a method the
//! daemon doesn't know gets the error `unknown_method`. So additions need no new version. What a peer must not
//! misread needs one, and that includes a new value in an existing enum field.

use std::io;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

use crate::session::{Command, CommandError, CommandResult, Envelope, Response, Snapshot};

/// This capy's version, everywhere it says one. `CAPY_VERSION_OVERRIDE` replaces it when capy is built (never when it
/// runs): scripts/test-upgrade.sh builds a second binary that calls itself a newer version
pub const VERSION: &str = match option_env!("CAPY_VERSION_OVERRIDE") {
    Some(version) if !version.is_empty() => version,
    _ => env!("CARGO_PKG_VERSION"),
};

/// The protocol versions this capy speaks. From version 2 on: `min = max - 1` (section 4.3)
pub const PROTOCOL: Range = Range { min: 1, max: 1 };

/// Longest line a client may send: a message with images
pub const MAX_INBOUND: usize = 32 * 1024 * 1024;
/// Longest line the daemon sends
pub const MAX_OUTBOUND: usize = 8 * 1024 * 1024;
/// Longest line a client reads. More than the daemon's events have: the reply to `queue.take` has the images of a
/// message, which may be as large as a client sent them
pub const MAX_REPLY: usize = MAX_INBOUND + 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Range {
    pub min: u32,
    pub max: u32,
}

impl Range {
    /// The highest version in both ranges
    pub fn common(self, other: Range) -> Option<u32> {
        let version = self.max.min(other.max);
        (version >= self.min.max(other.min)).then_some(version)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Handshake. The shape of these objects is frozen: every later version must be able to read them. Fields may be added

/// The client's first line
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "capy", rename_all = "snake_case")]
pub enum FromClient {
    Hello(Hello),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: Range,
    pub client: ClientInfo,
    /// Additive features this client has. `approvals`: it can answer an approval
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// The last seq the client has (it reconnects): only later events are replayed. None: all of them
    #[serde(default)]
    pub resume_after: Option<u64>,
    /// False: replay nothing. `capy -p` only wants what its own turn does
    #[serde(default = "yes")]
    pub replay: bool,
    /// From a file that commands can't read. Only some systems need it (daemon/token.rs)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

fn yes() -> bool {
    true
}

/// The capability of a client that can answer approvals
pub const APPROVALS: &str = "approvals";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientInfo {
    /// `tui`, `print` or `cli`
    pub kind: String,
    pub version: String,
    /// The client's executable. A daemon follows its newest client (section 5.4)
    #[serde(default)]
    pub exe: Option<String>,
}

impl Hello {
    /// This capy's hello, for a client of this kind
    pub fn new(kind: &str) -> Self {
        Self {
            protocol: PROTOCOL,
            client: ClientInfo {
                kind: kind.to_string(),
                version: VERSION.to_string(),
                exe: std::env::current_exe()
                    .ok()
                    .map(|exe| exe.to_string_lossy().into_owned()),
            },
            capabilities: Vec::new(),
            resume_after: None,
            replay: true,
            token: None,
        }
    }

    /// The TUI: it draws the whole thread and answers approvals
    pub fn tui() -> Self {
        Self {
            capabilities: vec![APPROVALS.to_string()],
            ..Self::new("tui")
        }
    }

    /// `capy -p`: nobody there to approve, and earlier turns aren't printed
    pub fn print() -> Self {
        Self {
            replay: false,
            ..Self::new("print")
        }
    }

    pub fn can_approve(&self) -> bool {
        self.capabilities.iter().any(|c| c == APPROVALS)
    }
}

/// The daemon's first line
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "capy", rename_all = "snake_case")]
pub enum FromDaemon {
    Welcome(Box<Welcome>),
    Incompatible(Incompatible),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Welcome {
    /// The version both sides speak from here on
    pub protocol: u32,
    pub daemon: DaemonInfo,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub thread: Snapshot,
}

/// What this daemon can do beyond the bare protocol
/// `tasks`: `task.list`, `task.output` and `task.stop`. `waiting`: `turn.steer`, `turn.queue`, `queue.list` and `queue.take`.
/// `sandbox`: `access.allow`, `access.close`, `sandbox.get`, `sandbox.set`, and a `scope` in `approval.answer`
/// `undo`: `undo.preview`, `undo.apply` and `undo.redo`. `diff`: `diff.get`. `command`: `thread.command`
pub const CAPABILITIES: &[&str] = &[
    "images", "skills", "mcp", "tasks", "waiting", "compact", "agents", "sandbox", "undo", "diff",
    "command",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub version: String,
    pub pid: u32,
}

impl DaemonInfo {
    pub fn this() -> Self {
        Self {
            version: VERSION.to_string(),
            pid: std::process::id(),
        }
    }
}

/// No common version: the connection ends after this
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Incompatible {
    pub protocol: Range,
    pub daemon: DaemonInfo,
    /// A turn is running
    pub busy: bool,
    /// The daemon will replace itself with the client's version once idle, so trying again helps
    pub will_upgrade: bool,
    /// For the user
    pub message: String,
}

impl Incompatible {
    pub fn new(ours: Range, theirs: Range, busy: bool, will_upgrade: bool) -> Self {
        let message = if theirs.max < ours.min {
            format!(
                "This thread is hosted by capy {VERSION}, which is newer. Restart capy to update."
            )
        } else if will_upgrade {
            format!(
                "This thread is still running on capy {VERSION}. It switches when its turn ends."
            )
        } else {
            format!(
                "This thread is still running on capy {VERSION}, which is too old for this client. \
                 Try again when it has stopped."
            )
        };
        Self {
            protocol: ours,
            daemon: DaemonInfo::this(),
            busy,
            will_upgrade,
            message,
        }
    }

    /// The client didn't show the token
    pub fn without_token(ours: Range, busy: bool) -> Self {
        Self {
            protocol: ours,
            daemon: DaemonInfo::this(),
            busy,
            will_upgrade: false,
            message: "This client didn't show the token that capy keeps in its own folder. If it is an older capy, \
                      restart it. A command in the sandbox isn't let in."
                .to_string(),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Messages

#[derive(Serialize)]
struct RequestOut<'a> {
    id: u64,
    #[serde(flatten)]
    command: &'a Command,
}

/// A request line. Fails when it is over the limit
pub fn request(id: u64, command: &Command) -> Result<Vec<u8>, CommandError> {
    let line = encode(&RequestOut { id, command });
    if line.len() > MAX_INBOUND {
        return Err(CommandError::new(
            crate::session::ErrorCode::TooLarge,
            format!(
                "This message is too large ({} MiB; the limit is {} MiB)",
                line.len() / (1024 * 1024),
                MAX_INBOUND / (1024 * 1024)
            ),
        ));
    }
    Ok(line)
}

/// A request as the daemon reads it: its id, and the command or why it isn't one
#[derive(Debug, PartialEq)]
pub struct RequestIn {
    pub id: u64,
    pub command: Result<Command, CommandError>,
}

/// Read a client's line. Err: not JSON, the connection can't go on. None: some message this capy doesn't know
pub fn parse_request(line: &[u8]) -> serde_json::Result<Option<RequestIn>> {
    let mut value: Value = serde_json::from_slice(line)?;
    let (Some(id), Some(method)) = (value["id"].as_u64(), value["method"].as_str()) else {
        return Ok(None);
    };
    let method = method.to_string();
    let command = Command::parse(&method, value["params"].take());
    Ok(Some(RequestIn { id, command }))
}

/// A reply line
pub fn reply(id: u64, result: &CommandResult) -> Vec<u8> {
    #[derive(Serialize)]
    struct Reply<'a> {
        id: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<&'a Response>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<&'a CommandError>,
    }
    encode(&Reply {
        id,
        result: result.as_ref().ok(),
        error: result.as_ref().err(),
    })
}

/// What a client reads after the handshake
#[derive(Debug, PartialEq)]
pub enum ToClient {
    Event(Envelope),
    Reply(u64, CommandResult),
}

/// Read a daemon's line. Err: not JSON. None: an event or message this capy doesn't know
pub fn parse_message(line: &[u8]) -> serde_json::Result<Option<ToClient>> {
    let mut value: Value = serde_json::from_slice(line)?;
    if value.get("event").is_some() {
        return Ok(serde_json::from_value(value).ok().map(ToClient::Event));
    }
    let Some(id) = value["id"].as_u64() else {
        return Ok(None);
    };
    let unreadable = |e: serde_json::Error| {
        CommandError::new(
            crate::session::ErrorCode::Other,
            format!("couldn't read the reply: {e}"),
        )
    };
    let result = if value.get("error").is_some() {
        Err(serde_json::from_value(value["error"].take()).unwrap_or_else(unreadable))
    } else {
        serde_json::from_value(value["result"].take()).map_err(unreadable)
    };
    Ok(Some(ToClient::Reply(id, result)))
}

// ---------------------------------------------------------------------------------------------------------------
// Framing

/// One value as a line, newline included
pub fn encode(value: &impl Serialize) -> Vec<u8> {
    // Our own types with string keys and lossy paths: nothing in them can fail to serialize
    let mut line = serde_json::to_vec(value).expect("protocol types serialize");
    line.push(b'\n');
    line
}

/// Reads lines up to a limit
pub struct FrameReader<R> {
    reader: BufReader<R>,
    line: Vec<u8>,
    max: usize,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(reader: R, max: usize) -> Self {
        Self {
            reader: BufReader::with_capacity(64 * 1024, reader),
            line: Vec::new(),
            max,
        }
    }

    /// The next line, without its newline; empty lines are skipped. None at the end of the stream (an unfinished
    /// last line is dropped: its sender is gone). A line over the limit is an error, before it is all in memory.
    ///
    /// Cancel safe: what was read of a line stays here for the next call
    pub async fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            let chunk = self.reader.fill_buf().await?;
            if chunk.is_empty() {
                return Ok(None);
            }
            let end = chunk.iter().position(|&b| b == b'\n');
            let take = end.unwrap_or(chunk.len());
            if self.line.len() + take >= self.max {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("a line over the limit of {} bytes", self.max),
                ));
            }
            self.line.extend_from_slice(&chunk[..take]);
            self.reader.consume(take + usize::from(end.is_some()));
            if end.is_some() && !self.line.is_empty() {
                return Ok(Some(std::mem::take(&mut self.line)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::Until;
    use crate::session::{ErrorCode, Event, METHODS, Topic, TurnSend};
    use serde_json::json;
    use tokio::io::AsyncWriteExt;

    fn range(min: u32, max: u32) -> Range {
        Range { min, max }
    }

    #[test]
    fn the_highest_common_version_wins() {
        assert_eq!(range(1, 1).common(range(1, 1)), Some(1));
        assert_eq!(range(1, 3).common(range(2, 5)), Some(3));
        assert_eq!(range(2, 5).common(range(1, 3)), Some(3));
        assert_eq!(range(1, 9).common(range(4, 4)), Some(4));
        assert_eq!(range(1, 2).common(range(3, 4)), None);
        assert_eq!(range(3, 4).common(range(1, 2)), None);
    }

    #[test]
    fn hello_has_the_documented_shape_and_tolerates_more() {
        let hello = FromClient::Hello(Hello::tui());
        let value = serde_json::to_value(&hello).unwrap();
        assert_eq!(value["capy"], "hello");
        assert_eq!(value["protocol"], json!({"min": 1, "max": 1}));
        assert_eq!(value["client"]["kind"], "tui");
        assert_eq!(value["capabilities"], json!(["approvals"]));
        assert_eq!(value["resume_after"], Value::Null);
        assert_eq!(serde_json::from_value::<FromClient>(value).unwrap(), hello);
        // The least a client can send, and fields from the future
        let FromClient::Hello(hello) = serde_json::from_value(json!({
            "capy": "hello", "protocol": {"min": 1, "max": 7, "beta": 8},
            "client": {"kind": "watch", "version": "9.0.0", "os": "plan9"}, "color": "green",
        }))
        .unwrap();
        assert_eq!(hello.protocol, range(1, 7));
        assert!(hello.replay && !hello.can_approve() && hello.resume_after.is_none());
        assert!(!Hello::print().can_approve());
    }

    #[test]
    fn incompatible_says_who_has_to_move() {
        let old_client = Incompatible::new(range(2, 3), range(1, 1), true, false);
        assert!(old_client.message.contains("Restart capy to update"));
        let new_client = Incompatible::new(range(1, 1), range(2, 3), false, false);
        assert!(new_client.message.contains("too old for this client"));
        let waiting = Incompatible::new(range(1, 1), range(2, 3), true, true);
        assert!(waiting.will_upgrade && waiting.message.contains("switches when its turn ends"));
        let value = serde_json::to_value(FromDaemon::Incompatible(old_client)).unwrap();
        assert_eq!(value["capy"], "incompatible");
        assert_eq!(value["protocol"], json!({"min": 2, "max": 3}));
        assert_eq!(
            (&value["busy"], &value["will_upgrade"]),
            (&json!(true), &json!(false))
        );
        assert_eq!(value["daemon"]["pid"], std::process::id());
    }

    #[test]
    fn every_command_round_trips_as_a_request() {
        let commands = [
            Command::TurnSend(TurnSend::text("hi")),
            Command::TurnSteer(TurnSend::text("no, the other one")),
            Command::TurnQueue(TurnSend::text("then this")),
            Command::ThreadCompact {
                focus: Some("the API".into()),
            },
            Command::UserRan(crate::session::UserCommand {
                id: "u1".into(),
                command: "cargo test".into(),
                output: "ok".into(),
                exit_code: Some(0),
                ended: None,
            }),
            Command::QueueList,
            Command::QueueTake { id: 2 },
            Command::TaskList,
            Command::TaskOutput { id: 1 },
            Command::TaskStop { id: 1 },
            Command::TurnCancel,
            Command::ApprovalAnswer {
                approval_id: 3,
                allow: true,
                scope: Some(Until::Thread),
            },
            Command::AccessAllow {
                what: "~/.taskly".into(),
                write: true,
                until: Until::Project,
                sure: false,
            },
            Command::AccessClose {
                what: "docker".into(),
                until: Until::Always,
            },
            Command::SandboxGet,
            Command::SandboxSet { on: false },
            Command::SetModel {
                model: "a/b".into(),
                effort: None,
                save: true,
            },
            Command::ModelsList,
            Command::InfoGet {
                topic: Topic::Skills,
            },
            Command::DaemonStatus,
            Command::DaemonUpgrade {
                exe: "/opt/capy".into(),
                allow_downgrade: true,
            },
            Command::DaemonShutdown { force: true },
            Command::UndoPreview { turn: Some(2) },
            Command::UndoApply {
                turn: 2,
                token: "t".into(),
            },
            Command::UndoRedo { undone: Some(9) },
            Command::DiffGet { all: true },
            Command::Ping,
        ];
        let mut methods = Vec::new();
        for (id, command) in commands.into_iter().enumerate() {
            let line = request(id as u64, &command).unwrap();
            assert_eq!(line.iter().filter(|&&b| b == b'\n').count(), 1);
            let value: Value = serde_json::from_slice(&line).unwrap();
            methods.push(value["method"].as_str().unwrap().to_string());
            let parsed = parse_request(&line).unwrap().unwrap();
            assert_eq!(
                parsed,
                RequestIn {
                    id: id as u64,
                    command: Ok(command)
                }
            );
        }
        // The list of known methods is complete
        assert_eq!(methods, METHODS);
    }

    #[test]
    fn requests_that_dont_fit_are_errors_and_other_messages_are_ignored() {
        let parse = |value: Value| parse_request(value.to_string().as_bytes()).unwrap();
        // Methods without params take an empty object, null, or nothing
        for request in [
            json!({"id": 1, "method": "ping"}),
            json!({"id": 1, "method": "ping", "params": {}}),
            json!({"id": 1, "method": "ping", "params": null, "extra": [1]}),
        ] {
            assert_eq!(parse(request).unwrap().command, Ok(Command::Ping));
        }
        // Params whose fields are all optional can be left out
        assert_eq!(
            parse(json!({"id": 1, "method": "daemon.shutdown"}))
                .unwrap()
                .command,
            Ok(Command::DaemonShutdown { force: false })
        );
        let unknown = parse(json!({"id": 4, "method": "turn.rewind", "params": {}})).unwrap();
        let error = unknown.command.unwrap_err();
        assert_eq!((unknown.id, error.code), (4, ErrorCode::UnknownMethod));
        assert!(error.message.contains("turn.rewind"), "{}", error.message);
        let bad = parse(json!({"id": 5, "method": "approval.answer", "params": {"allow": "yes"}}));
        assert_eq!(
            bad.unwrap().command.unwrap_err().code,
            ErrorCode::InvalidParams
        );
        assert_eq!(parse(json!({"note": "from the future"})), None);
        assert_eq!(parse(json!([1, 2])), None);
        assert!(parse_request(b"{oops").is_err());
    }

    #[test]
    fn a_request_over_the_limit_is_refused_before_it_is_sent() {
        let send = Command::TurnSend(TurnSend::text("x".repeat(MAX_INBOUND)));
        let error = request(1, &send).unwrap_err();
        assert_eq!(error.code, ErrorCode::TooLarge);
        assert!(
            error.message.contains("too large (32 MiB"),
            "{}",
            error.message
        );
    }

    #[test]
    fn clients_ignore_what_they_dont_know() {
        let parse = |value: Value| parse_message(value.to_string().as_bytes()).unwrap();
        assert_eq!(
            parse(json!({"event": "confetti", "seq": 9, "data": {}})),
            None
        );
        assert_eq!(parse(json!({"hint": 1})), None);
        assert_eq!(
            parse(json!({"event": "text_delta", "data": {"text": "hi", "lang": "en"}, "ts": 1})),
            Some(ToClient::Event(Envelope {
                seq: None,
                event: Event::TextDelta { text: "hi".into() }
            }))
        );
        assert_eq!(
            parse(json!({"id": 2, "result": {"turn": 5, "queued": false}})),
            Some(ToClient::Reply(2, Ok(Response::Turn { turn: 5 })))
        );
        // An error code from a newer daemon keeps its message
        let Some(ToClient::Reply(3, Err(error))) =
            parse(json!({"id": 3, "error": {"code": "hibernating", "message": "one moment"}}))
        else {
            panic!("not an error reply");
        };
        assert_eq!(
            (error.code, error.message.as_str()),
            (ErrorCode::Other, "one moment")
        );
        let line = reply(3, &Err(CommandError::new(ErrorCode::Busy, "wait")));
        assert_eq!(
            serde_json::from_slice::<Value>(&line).unwrap(),
            json!({"id": 3, "error": {"code": "busy", "message": "wait"}})
        );
        let line = reply(4, &Ok(Response::Empty {}));
        assert_eq!(
            serde_json::from_slice::<Value>(&line).unwrap(),
            json!({"id": 4, "result": {}})
        );
    }

    #[tokio::test]
    async fn frames_survive_any_chunking_and_cancelled_reads() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let mut frames = FrameReader::new(reader, 100);
        writer.write_all(b"{\"a\"").await.unwrap();
        // A read given up halfway loses nothing
        let early = tokio::time::timeout(std::time::Duration::from_millis(20), frames.next()).await;
        assert!(early.is_err());
        writer.write_all(b":1}\n\n\n{\"b\":2}\ntorn").await.unwrap();
        drop(writer);
        assert_eq!(frames.next().await.unwrap().unwrap(), b"{\"a\":1}");
        assert_eq!(frames.next().await.unwrap().unwrap(), b"{\"b\":2}");
        assert_eq!(frames.next().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_line_over_the_limit_is_an_error() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let mut frames = FrameReader::new(reader, 10);
        // The limit counts the newline: 9 bytes and a newline fit, 10 bytes don't
        writer.write_all(b"123456789\n1234567890").await.unwrap();
        assert_eq!(frames.next().await.unwrap().unwrap(), b"123456789");
        let error = frames.next().await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
