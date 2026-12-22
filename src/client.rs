//! The client's end of a thread: requests with their replies, and the thread's events. The TUI and `capy -p` only
//! ever talk to a [`Client`].
//!
//! It speaks the protocol (proto.rs) over any byte stream. [`embedded`] hosts the session in this process and talks
//! to it through an in-memory pipe; daemon/spawn.rs connects to a background process over a Unix socket. Both go
//! through the same connection code on the other side (daemon/conn.rs), so there is one behaviour to test.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

use crate::daemon::conn;
use crate::proto::{self, FrameReader, FromClient, FromDaemon, Hello, ToClient};
use crate::session::{
    self, Command, CommandResult, End, Envelope, Event, Handle, Session, Snapshot,
};

/// How long the daemon may stay silent during the handshake and the replay
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The in-memory pipe's buffer
const PIPE: usize = 256 * 1024;

/// A connection to a thread. Dropping it disconnects: an embedded session then ends, a daemon goes on
pub struct Client {
    outgoing: mpsc::UnboundedSender<Vec<u8>>,
    waiting: Arc<Mutex<Waiting>>,
    next_id: AtomicU64,
    /// Events in the order the session emitted them, starting with the replay. try_recv suits a draw loop; recv
    /// suits async code. The channel ends when the connection does
    pub events: mpsc::UnboundedReceiver<Envelope>,
    /// The thread as it was when the client connected
    pub snapshot: Snapshot,
    /// The session, when it runs in this process
    engine: Option<Handle>,
    reader: AbortHandle,
}

/// Requests without a reply yet. None once the connection is gone: nothing will be answered any more
struct Waiting(Option<HashMap<u64, oneshot::Sender<CommandResult>>>);

/// Why a client couldn't connect
#[derive(Debug)]
pub enum ConnectError {
    /// The other end closed before it said welcome: it is about to exit
    Closed,
    /// No common protocol version; the text is the daemon's, for the user
    Incompatible(String),
    Protocol(String),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::Closed => {
                f.write_str("the connection closed before the handshake was done")
            }
            ConnectError::Incompatible(message) => f.write_str(message),
            ConnectError::Protocol(problem) => write!(f, "couldn't talk to the thread: {problem}"),
        }
    }
}

impl std::error::Error for ConnectError {}

/// Host a session in this process and connect to it over an in-memory pipe. Not from async code: it waits for the
/// handshake
pub fn embedded(
    config: session::Config,
    hello: Hello,
    runtime: &tokio::runtime::Handle,
) -> Result<Client, ConnectError> {
    let session = Session::spawn(config, runtime);
    let (ours, theirs) = tokio::io::duplex(PIPE);
    runtime.spawn(conn::serve(
        theirs,
        session.clone(),
        conn::Options::embedded(),
    ));
    runtime.block_on(connect(ours, hello, Some(session)))
}

/// Shake hands over `stream` and take in the replay. When this returns, `events` holds everything up to `synced`:
/// the replayed events, then `synced` itself if a turn is in progress (otherwise it says nothing)
pub async fn connect<S>(
    stream: S,
    hello: Hello,
    engine: Option<Handle>,
) -> Result<Client, ConnectError>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (read, mut write) = tokio::io::split(stream);
    write
        .write_all(&proto::encode(&FromClient::Hello(hello)))
        .await
        .map_err(|_| ConnectError::Closed)?;
    let mut frames = FrameReader::new(read, proto::MAX_OUTBOUND);
    let line = next(&mut frames).await?.ok_or(ConnectError::Closed)?;
    let welcome = match serde_json::from_slice(&line) {
        Ok(FromDaemon::Welcome(welcome)) => welcome,
        Ok(FromDaemon::Incompatible(refusal)) => {
            return Err(ConnectError::Incompatible(refusal.message));
        }
        Err(e) => return Err(ConnectError::Protocol(format!("a bad handshake: {e}"))),
    };

    let (events, events_rx) = mpsc::unbounded_channel();
    loop {
        let line = next(&mut frames).await?.ok_or(ConnectError::Closed)?;
        let message = proto::parse_message(&line)
            .map_err(|e| ConnectError::Protocol(format!("a line that isn't JSON: {e}")))?;
        let Some(ToClient::Event(envelope)) = message else {
            continue;
        };
        let synced = match &envelope.event {
            Event::Synced { turn } => Some(turn.is_some()),
            _ => None,
        };
        if synced != Some(false) {
            let _ = events.send(envelope);
        }
        if synced.is_some() {
            break;
        }
    }

    let waiting = Arc::new(Mutex::new(Waiting(Some(HashMap::new()))));
    let (outgoing, mut lines) = mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        while let Some(line) = lines.recv().await {
            if write.write_all(&line).await.is_err() {
                break;
            }
        }
        // The client is gone: say so, even while the reading half still exists
        let _ = write.shutdown().await;
    });
    let reader = tokio::spawn(read_messages(frames, events, waiting.clone()));
    Ok(Client {
        outgoing,
        waiting,
        next_id: AtomicU64::new(1),
        events: events_rx,
        snapshot: welcome.thread,
        engine,
        reader: reader.abort_handle(),
    })
}

async fn next<R: AsyncRead + Unpin>(
    frames: &mut FrameReader<R>,
) -> Result<Option<Vec<u8>>, ConnectError> {
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, frames.next()).await {
        Ok(Ok(line)) => Ok(line),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
            Err(ConnectError::Protocol(e.to_string()))
        }
        // Reset by the peer: the same as an end of file
        Ok(Err(_)) => Ok(None),
        Err(_) => Err(ConnectError::Protocol(format!(
            "no answer within {} seconds",
            HANDSHAKE_TIMEOUT.as_secs()
        ))),
    }
}

/// Sort what arrives into events and replies until the connection ends
async fn read_messages<R: AsyncRead + Unpin>(
    mut frames: FrameReader<R>,
    events: mpsc::UnboundedSender<Envelope>,
    waiting: Arc<Mutex<Waiting>>,
) {
    /// Every request still waiting fails, however this task ends (it is aborted when the client is dropped)
    struct Hangup(Arc<Mutex<Waiting>>);
    impl Drop for Hangup {
        fn drop(&mut self) {
            lock(&self.0).0 = None;
        }
    }
    let waiting = Hangup(waiting);
    while let Ok(Some(line)) = frames.next().await {
        match proto::parse_message(&line) {
            Ok(Some(ToClient::Event(envelope))) => {
                let _ = events.send(envelope);
            }
            Ok(Some(ToClient::Reply(id, result))) => {
                let reply = lock(&waiting.0).0.as_mut().and_then(|w| w.remove(&id));
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
}

fn lock(waiting: &Mutex<Waiting>) -> std::sync::MutexGuard<'_, Waiting> {
    waiting.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Client {
    /// Send a command and wait for its reply. Events the session emitted while handling it are already queued
    /// in `events` when this returns
    pub async fn request(&self, command: Command) -> CommandResult {
        self.start(&command)?
            .await
            .unwrap_or_else(|_| Err(session::closed()))
    }

    /// The same, for synchronous code outside the runtime (the TUI's loop). Panics inside an async context
    pub fn blocking(&self, command: Command) -> CommandResult {
        self.start(&command)?
            .blocking_recv()
            .unwrap_or_else(|_| Err(session::closed()))
    }

    fn start(
        &self,
        command: &Command,
    ) -> Result<oneshot::Receiver<CommandResult>, session::CommandError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let line = proto::request(id, command)?;
        let (reply, answer) = oneshot::channel();
        lock(&self.waiting)
            .0
            .as_mut()
            .ok_or_else(session::closed)?
            .insert(id, reply);
        self.outgoing.send(line).map_err(|_| session::closed())?;
        Ok(answer)
    }

    /// Leave the thread. An embedded session ends: a running turn is cancelled and the thread flushed and unlocked
    /// when this returns. A daemon keeps the thread and only notices the client is gone
    pub async fn close(self) {
        if let Some(engine) = &self.engine {
            engine.close(End::Cancelled).await;
        }
    }

    /// The same, for the TUI's loop
    pub fn close_blocking(&self) {
        if let Some(engine) = &self.engine {
            engine.close_blocking(End::Cancelled);
        }
    }

    /// The thread lives in another process, so other clients may act on it and it goes on without this one
    pub fn is_remote(&self) -> bool {
        self.engine.is_none()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// Test hooks into the session of an embedded client
#[cfg(test)]
impl Client {
    pub fn engine(&self) -> &Handle {
        self.engine.as_ref().expect("an embedded client")
    }

    /// Wait until the session has handled everything sent to it so far, agent events included
    pub fn sync(&self) {
        self.blocking(Command::Ping).unwrap();
    }

    pub fn start_test_turn(&self) -> mpsc::UnboundedSender<crate::agent::AgentEvent> {
        let agent = self.engine().test_op(session::TestOp::StartTurn);
        self.sync();
        agent
    }

    pub fn push_history(&self, message: crate::llm::Message) {
        self.engine()
            .test_send(session::TestOp::PushHistory(message));
        self.sync();
    }

    pub fn history(&self) -> Vec<crate::llm::Message> {
        self.engine().test_op(session::TestOp::History)
    }

    pub fn system_prompt(&self) -> String {
        self.engine().test_op(session::TestOp::System)
    }

    pub fn usage(&self) -> (Vec<session::UsageRow>, u64) {
        self.engine().test_op(session::TestOp::Usage)
    }

    pub fn state(&self) -> session::State {
        self.engine().test_op(session::TestOp::State)
    }

    /// Every event queued so far
    pub fn drain(&mut self) -> Vec<Event> {
        self.drain_envelopes()
            .into_iter()
            .map(|envelope| envelope.event)
            .collect()
    }

    /// The same with their seq
    pub fn drain_envelopes(&mut self) -> Vec<Envelope> {
        let mut events = Vec::new();
        while let Ok(envelope) = self.events.try_recv() {
            events.push(envelope);
        }
        events
    }
}
