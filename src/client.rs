//! The client's end of a thread: requests with their replies, and the thread's events. The TUI and `capy -p` only
//! ever talk to a [`Client`].
//!
//! It speaks the protocol (proto.rs) over any byte stream. [`embedded`] hosts the session in this process and talks
//! to it through an in-memory pipe; daemon/spawn.rs connects to a background process over a Unix socket. Both go
//! through the same connection code on the other side (daemon/conn.rs), so there is one behaviour to test.
//!
//! # Reconnecting
//!
//! A client with a [`Dial`] survives its connection (design sections 1.7, 4.5 and 5.5). One task, the [`Link`], owns
//! the connection and the requests that have no reply yet:
//!
//! - The connection ends without a goodbye, or after `closing {reconnect: true}` (this client was too slow, or the
//!   daemon is replacing itself): the link dials at once and says hello with `resume_after`, the last seq it has. The
//!   reason in `closing` doesn't matter, only `reconnect` does. `Dial` returns to the same socket for as long as the
//!   thread's lock is held, and starts a new daemon only when nobody holds it.
//!   A request may still be answered after `closing`, so the link reads to the end of the old connection first.
//! - After the welcome come [`Update::Restored`], the durable events the client missed, and `synced`, in that order in
//!   the one channel. An event is never delivered twice: seqs the client has are dropped.
//! - Requests without a reply are sent again, except `daemon.shutdown`. All others can be repeated: `turn.send` is
//!   recognised by its `client_msg_id`, and the rest set or ask for something. A request nobody waits for any more (its
//!   [`Reply`] was dropped) isn't sent again.
//! - A daemon that refuses a request with `upgrading` gets it again: over the next connection, or on this one after a
//!   moment if the upgrade is called off.
//! - After `closing {reconnect: false}` (it was stopped on purpose), or when dialling fails, the link is
//!   [down](Down). It doesn't try on its own then; the next request makes it dial.

use std::collections::BTreeMap;
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::daemon::conn;
use crate::proto::{
    self, DaemonInfo, FrameReader, FromClient, FromDaemon, Hello, ToClient, Welcome,
};
use crate::session::{
    self, ClosingReason, Command, CommandError, CommandResult, End, Envelope, ErrorCode, Event,
    Handle, Session, Snapshot,
};

/// How long the daemon may stay silent during the handshake and the replay
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The in-memory pipe's buffer
const PIPE: usize = 256 * 1024;
/// When to repeat a request that was refused with `upgrading`, if the connection is still there
const UPGRADE_RETRY: Duration = Duration::from_millis(100);
/// After `closing` the other side sends the replies it still has and hangs up. If it doesn't, the client does
const LAST_REPLIES: Duration = Duration::from_secs(1);
/// A connection that breaks sooner than this wasn't a good one…
const SETTLED: Duration = Duration::from_secs(10);
/// …and after so many of them in a row the link gives up: the daemon crashes on this thread
const MAX_UNSETTLED: u32 = 3;

/// A connection to a thread. Dropping it disconnects: an embedded session then ends, a daemon goes on
pub struct Client {
    outgoing: mpsc::UnboundedSender<Request>,
    next_id: AtomicU64,
    /// What happens on the thread and to the connection, in order, starting with the replay. try_recv suits a draw
    /// loop (see [`changed`](Client::changed)); recv suits async code. The channel ends after a [`Down`] that is final
    pub updates: mpsc::UnboundedReceiver<Update>,
    /// The thread as it was when the client first connected
    pub snapshot: Snapshot,
    /// What the other side can do (proto.rs), when the client first connected
    pub capabilities: Vec<String>,
    /// The session, when it runs in this process
    engine: Option<Handle>,
    wake: Arc<Notify>,
    /// Whether the connection stands
    up: watch::Receiver<bool>,
}

/// One item of [`Client::updates`]
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    Event(Envelope),
    /// The connection broke; the client is getting it back. Nothing arrives until `Restored` or `Down`
    Reconnecting,
    /// Connected again. The events that were missed follow, then `synced` (always, also without a running turn)
    Restored(Box<Restored>),
    Down(Down),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Restored {
    pub snapshot: Snapshot,
    pub capabilities: Vec<String>,
    pub daemon: DaemonInfo,
    /// Another process has the thread now: the one before died, or was stopped
    pub respawned: bool,
    /// The thread has less than this client saw (its last records never reached the disk). What follows is the whole
    /// thread, to be shown in place of what is there
    pub reset: bool,
}

/// Why there is no connection. Except after `Gone`, and in a client that can't dial, the next request tries again
#[derive(Debug, Clone, PartialEq)]
pub enum Down {
    /// The thread's process ended on purpose
    Stopped(ClosingReason),
    /// It can't be reached or started; the text is for the user
    Failed(String),
    /// The conversation was only in the memory of a process that is gone
    Gone,
}

/// Gets a client back to its thread. daemon/spawn.rs has the real one
pub trait Dial: Send + 'static {
    /// Connect to the process that hosts the thread and shake hands, starting one if there is none. The error is for
    /// the user. Dropping the future gives up
    fn dial(&mut self, hello: Hello) -> Dialling<'_>;
}

pub type Dialling<'a> = Pin<Box<dyn Future<Output = Result<Connection, String>> + Send + 'a>>;

/// A connection after the handshake and the replay
pub struct Connection {
    frames: FrameReader<Box<dyn AsyncRead + Send + Unpin>>,
    write: Box<dyn AsyncWrite + Send + Unpin>,
    welcome: Box<Welcome>,
    /// The replayed events, then `synced`
    replay: Vec<Envelope>,
}

/// Why a client couldn't connect
#[derive(Debug)]
pub enum ConnectError {
    /// The other end closed before it said welcome: it is about to exit
    Closed,
    /// No common protocol version
    Incompatible {
        /// The daemon's words, for the user
        message: String,
        /// It becomes this client's version as soon as it is idle, so trying again helps
        will_upgrade: bool,
    },
    Protocol(String),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::Closed => {
                f.write_str("the connection closed before the handshake was done")
            }
            ConnectError::Incompatible { message, .. } => f.write_str(message),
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
    runtime.block_on(async {
        let connection = handshake(ours, &hello).await?;
        Ok(Client::new(connection, hello, None, Some(session)))
    })
}

/// Say hello over `stream` and take in the replay
pub async fn handshake<S>(stream: S, hello: &Hello) -> Result<Connection, ConnectError>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (read, write) = tokio::io::split(stream);
    let mut write: Box<dyn AsyncWrite + Send + Unpin> = Box::new(write);
    write
        .write_all(&proto::encode(&FromClient::Hello(hello.clone())))
        .await
        .map_err(|_| ConnectError::Closed)?;
    let read: Box<dyn AsyncRead + Send + Unpin> = Box::new(read);
    let mut frames = FrameReader::new(read, proto::MAX_REPLY);
    let line = next(&mut frames).await?.ok_or(ConnectError::Closed)?;
    let welcome = match serde_json::from_slice(&line) {
        Ok(FromDaemon::Welcome(welcome)) => welcome,
        Ok(FromDaemon::Incompatible(refusal)) => {
            return Err(ConnectError::Incompatible {
                message: refusal.message,
                will_upgrade: refusal.will_upgrade,
            });
        }
        Err(e) => return Err(ConnectError::Protocol(format!("a bad handshake: {e}"))),
    };
    let mut replay = Vec::new();
    loop {
        let line = next(&mut frames).await?.ok_or(ConnectError::Closed)?;
        let message = proto::parse_message(&line)
            .map_err(|e| ConnectError::Protocol(format!("a line that isn't JSON: {e}")))?;
        let Some(ToClient::Event(envelope)) = message else {
            continue;
        };
        let synced = matches!(envelope.event, Event::Synced { .. });
        replay.push(envelope);
        if synced {
            break;
        }
    }
    Ok(Connection {
        frames,
        write,
        welcome,
        replay,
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

// ---------------------------------------------------------------------------------------------------------------
// The link

/// A request on its way
struct Request {
    id: u64,
    line: Arc<Vec<u8>>,
    reply: oneshot::Sender<CommandResult>,
    /// It may be sent again over another connection
    repeat: bool,
}

/// How a connection ended
enum Ended {
    /// The client is gone
    Left,
    /// The other side said goodbye for good
    Closed(ClosingReason),
    Broken {
        /// The other side said that it would end and wants this client back
        announced: bool,
    },
}

/// What `closing` said
enum Closing {
    /// Come back
    Back,
    Final(ClosingReason),
}

impl Closing {
    /// What the end of the connection means after it, or without one
    fn end(closing: Option<(Self, Instant)>) -> Ended {
        match closing {
            None => Ended::Broken { announced: false },
            Some((Closing::Back, _)) => Ended::Broken { announced: true },
            Some((Closing::Final(reason), _)) => Ended::Closed(reason),
        }
    }
}

/// Never, without a time
async fn until(time: Option<Instant>) {
    match time {
        Some(time) => tokio::time::sleep_until(time).await,
        None => std::future::pending().await,
    }
}

/// The task between a [`Client`] and its connections
struct Link {
    /// The hello of the first connection
    hello: Hello,
    dial: Option<Box<dyn Dial>>,
    requests: mpsc::UnboundedReceiver<Request>,
    updates: mpsc::UnboundedSender<Update>,
    wake: Arc<Notify>,
    up: watch::Sender<bool>,
    /// Requests without a reply, by id: in the order they were made
    waiting: BTreeMap<u64, Request>,
    /// The last seq passed on
    last_seq: Option<u64>,
    /// The process that has the thread
    pid: u32,
}

impl Link {
    async fn run(mut self, mut connection: Connection) {
        let mut unsettled = 0;
        loop {
            let since = Instant::now();
            let ended = self.exchange(connection).await;
            self.up.send_replace(false);
            self.waiting.retain(|_, request| request.repeat);
            unsettled = match ended {
                Ended::Broken { announced: false } if since.elapsed() < SETTLED => unsettled + 1,
                _ => 0,
            };
            let mut down = match ended {
                Ended::Left => return,
                Ended::Closed(reason) => Down::Stopped(reason),
                Ended::Broken { .. } if self.dial.is_none() => {
                    Down::Failed("the process running this thread stopped unexpectedly".into())
                }
                Ended::Broken { .. } if unsettled >= MAX_UNSETTLED => {
                    Down::Failed("the connection to this thread keeps breaking".into())
                }
                Ended::Broken { .. } => match self.reconnect().await {
                    None => return,
                    Some(Ok(new)) => {
                        connection = new;
                        continue;
                    }
                    Some(Err(down)) => down,
                },
            };
            // Down, until a request wants the thread back
            connection = loop {
                let last = self.dial.is_none() || down == Down::Gone;
                self.fail_waiting(&down);
                self.tell(Update::Down(down));
                if last {
                    return;
                }
                unsettled = 0;
                match self.requests.recv().await {
                    None => return,
                    Some(request) => self.waiting.insert(request.id, request),
                };
                match self.reconnect().await {
                    None => return,
                    Some(Ok(new)) => break new,
                    Some(Err(why)) => down = why,
                }
            };
        }
    }

    fn tell(&self, update: Update) {
        let _ = self.updates.send(update);
        self.wake.notify_one();
    }

    /// Pass on an event, unless the client has it
    fn event(&mut self, envelope: Envelope) {
        if envelope.seq.is_some() {
            if envelope.seq <= self.last_seq {
                return;
            }
            self.last_seq = envelope.seq;
        }
        self.tell(Update::Event(envelope));
    }

    fn fail_waiting(&mut self, down: &Down) {
        let error = match down {
            Down::Failed(problem) => CommandError::new(ErrorCode::Closed, problem.clone()),
            Down::Stopped(_) | Down::Gone => session::closed(),
        };
        for (_, request) in std::mem::take(&mut self.waiting) {
            let _ = request.reply.send(Err(error.clone()));
        }
    }

    /// Get a connection back and pass on what was missed. None: the client left meanwhile
    async fn reconnect(&mut self) -> Option<Result<Connection, Down>> {
        self.tell(Update::Reconnecting);
        let mut dial = self.dial.take()?;
        let result = self.redial(&mut *dial).await;
        self.dial = Some(dial);
        let (mut connection, reset) = match result? {
            Ok(connected) => connected,
            Err(down) => return Some(Err(down)),
        };
        let daemon = connection.welcome.daemon.clone();
        let respawned = daemon.pid != self.pid;
        self.pid = daemon.pid;
        self.tell(Update::Restored(Box::new(Restored {
            snapshot: connection.welcome.thread.clone(),
            capabilities: connection.welcome.capabilities.clone(),
            daemon,
            respawned,
            reset,
        })));
        for envelope in std::mem::take(&mut connection.replay) {
            self.event(envelope);
        }
        self.up.send_replace(true);
        Some(Ok(connection))
    }

    /// Dial, and check that the thread is the one this client knows. The flag says that it has to be shown anew
    async fn redial(&mut self, dial: &mut dyn Dial) -> Option<Result<(Connection, bool), Down>> {
        let mut reset = false;
        loop {
            let hello = Hello {
                resume_after: self.last_seq,
                // `capy -p` wants no history, but it does want what it missed
                replay: true,
                ..self.hello.clone()
            };
            let mut dialling = dial.dial(hello);
            let connection = loop {
                tokio::select! {
                    result = &mut dialling => match result {
                        Ok(connection) => break connection,
                        Err(problem) => return Some(Err(Down::Failed(problem))),
                    },
                    request = self.requests.recv() => {
                        let request = request?;
                        self.waiting.insert(request.id, request);
                    }
                }
            };
            let thread = &connection.welcome.thread;
            if thread.last_seq >= self.last_seq {
                return Some(Ok((connection, reset)));
            }
            if thread.thread_id.is_none() {
                return Some(Err(Down::Gone));
            }
            self.last_seq = None;
            reset = true;
        }
    }

    /// Requests out, replies and events in, until the connection ends
    async fn exchange(&mut self, connection: Connection) -> Ended {
        let Connection {
            mut frames, write, ..
        } = connection;
        let (lines, queued) = mpsc::unbounded_channel();
        let writer = tokio::spawn(write_lines(write, queued));
        self.waiting.retain(|_, request| !request.reply.is_closed());
        for request in self.waiting.values() {
            let _ = lines.send(request.line.clone());
        }
        // What the other side said when it announced the end, and how long to wait for it
        let mut closing: Option<(Closing, Instant)> = None;
        // Requests refused because the daemon is about to replace itself, and when to try them here again
        let mut refused: Vec<u64> = Vec::new();
        let mut retry = Instant::now();
        let ended = loop {
            tokio::select! {
                line = frames.next() => {
                    let message = match line {
                        Ok(Some(line)) => proto::parse_message(&line),
                        Ok(None) | Err(_) => break Closing::end(closing),
                    };
                    match message {
                        Ok(Some(ToClient::Event(envelope))) => {
                            if let Event::Closing { reason, reconnect } = envelope.event {
                                let closed = if reconnect { Closing::Back } else { Closing::Final(reason) };
                                closing = Some((closed, Instant::now() + LAST_REPLIES));
                            } else {
                                self.event(envelope);
                            }
                        }
                        Ok(Some(ToClient::Reply(id, result))) => {
                            let upgrading = matches!(&result, Err(e) if e.code == ErrorCode::Upgrading);
                            if upgrading && self.waiting.get(&id).is_some_and(|r| r.repeat) {
                                refused.push(id);
                                retry = Instant::now() + UPGRADE_RETRY;
                            } else if let Some(request) = self.waiting.remove(&id) {
                                let _ = request.reply.send(result);
                                self.wake.notify_one();
                            }
                        }
                        Ok(None) => {}
                        Err(_) => break Ended::Broken { announced: false },
                    }
                }
                request = self.requests.recv() => match request {
                    None => break Ended::Left,
                    Some(request) => {
                        // Nobody reads it any more after `closing`
                        if closing.is_none() {
                            let _ = lines.send(request.line.clone());
                        }
                        self.waiting.insert(request.id, request);
                    }
                },
                () = until(closing.as_ref().map(|(_, limit)| *limit)) => break Closing::end(closing),
                () = tokio::time::sleep_until(retry), if !refused.is_empty() && closing.is_none() => {
                    for id in std::mem::take(&mut refused) {
                        if let Some(request) = self.waiting.get(&id) {
                            let _ = lines.send(request.line.clone());
                        }
                    }
                }
            }
        };
        // When the client left, the writer still sends what is queued and then says goodbye
        if !matches!(ended, Ended::Left) {
            writer.abort();
        }
        ended
    }
}

/// A task of its own, so that the link goes on reading while the other side is slow to take a large message
async fn write_lines(
    mut write: Box<dyn AsyncWrite + Send + Unpin>,
    mut lines: mpsc::UnboundedReceiver<Arc<Vec<u8>>>,
) {
    while let Some(line) = lines.recv().await {
        if write.write_all(&line).await.is_err() {
            break;
        }
    }
    let _ = write.shutdown().await;
}

// ---------------------------------------------------------------------------------------------------------------
// The client

/// The reply to a request, when it comes. Dropping it means nobody cares any more: the request then isn't repeated
/// over another connection
pub struct Reply(oneshot::Receiver<CommandResult>);

impl Reply {
    /// The reply, if it is there
    pub fn try_take(&mut self) -> Option<CommandResult> {
        match self.0.try_recv() {
            Ok(result) => Some(result),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(oneshot::error::TryRecvError::Closed) => Some(Err(session::closed())),
        }
    }
}

impl Client {
    /// A client on a connection that was just made with `hello`. `dial` gets it back when it breaks. When this returns,
    /// `updates` holds everything up to `synced`: the replayed events, then `synced` itself if a turn is in progress
    /// (otherwise it says nothing). Inside a runtime only
    pub fn new(
        mut connection: Connection,
        hello: Hello,
        dial: Option<Box<dyn Dial>>,
        engine: Option<Handle>,
    ) -> Self {
        let (outgoing, requests) = mpsc::unbounded_channel();
        let (updates, updates_rx) = mpsc::unbounded_channel();
        let (up, up_rx) = watch::channel(true);
        let wake = Arc::new(Notify::new());
        let snapshot = connection.welcome.thread.clone();
        let capabilities = connection.welcome.capabilities.clone();
        let pid = connection.welcome.daemon.pid;
        for envelope in std::mem::take(&mut connection.replay) {
            if envelope.event != (Event::Synced { turn: None }) {
                let _ = updates.send(Update::Event(envelope));
            }
        }
        let link = Link {
            hello,
            dial,
            requests,
            updates,
            wake: wake.clone(),
            up,
            waiting: BTreeMap::new(),
            last_seq: snapshot.last_seq,
            pid,
        };
        tokio::spawn(link.run(connection));
        Self {
            outgoing,
            next_id: AtomicU64::new(1),
            updates: updates_rx,
            snapshot,
            capabilities,
            engine,
            wake,
            up: up_rx,
        }
    }

    /// Send a command and wait for its reply, over as many connections as it takes. Events the session emitted while
    /// handling it are already queued in `updates` when this returns
    pub async fn request(&self, command: Command) -> CommandResult {
        let reply = self.start(&command)?;
        reply.0.await.unwrap_or_else(|_| Err(session::closed()))
    }

    /// The same, for synchronous code outside the runtime. Panics inside an async context
    pub fn blocking(&self, command: Command) -> CommandResult {
        let reply = self.start(&command)?;
        reply
            .0
            .blocking_recv()
            .unwrap_or_else(|_| Err(session::closed()))
    }

    /// Send a command without waiting
    pub fn start(&self, command: &Command) -> Result<Reply, CommandError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let line = Arc::new(proto::request(id, command)?);
        let (reply, answer) = oneshot::channel();
        let request = Request {
            id,
            line,
            reply,
            repeat: !matches!(command, Command::DaemonShutdown { .. }),
        };
        self.outgoing.send(request).map_err(|_| session::closed())?;
        Ok(Reply(answer))
    }

    /// Wait for a reply, but not longer than `limit` and not without a connection. None: it is still to come
    pub async fn wait(&self, reply: &mut Reply, limit: Duration) -> Option<CommandResult> {
        let mut up = self.up.clone();
        tokio::select! {
            biased;
            result = &mut reply.0 => Some(result.unwrap_or_else(|_| Err(session::closed()))),
            _ = up.wait_for(|up| !up) => None,
            () = tokio::time::sleep(limit) => None,
        }
    }

    /// Wait until something was added to `updates`, or a reply came, since the last call. For one waiter
    pub async fn changed(&self) {
        self.wake.notified().await;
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
        self.end_blocking(End::Cancelled);
    }

    /// The same. `end` says how a turn of an embedded session is recorded
    pub fn end_blocking(&self, end: End) {
        if let Some(engine) = &self.engine {
            engine.close_blocking(end);
        }
    }

    /// The thread lives in another process, so other clients may act on it and it goes on without this one
    pub fn is_remote(&self) -> bool {
        self.engine.is_none()
    }

    /// The session, when it runs in this process
    pub fn session(&self) -> Option<&Handle> {
        self.engine.as_ref()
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

    pub fn snapshot_now(&self) -> session::Snapshot {
        self.engine().test_op(session::TestOp::Snapshot)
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
        while let Ok(update) = self.updates.try_recv() {
            events.extend(update.envelope());
        }
        events
    }
}

#[cfg(test)]
impl Connection {
    /// As if it were a version without this
    pub fn without(mut self, capability: &str) -> Self {
        self.welcome.capabilities.retain(|c| c != capability);
        self
    }

    /// As if another process had answered
    pub fn with_pid(mut self, pid: u32) -> Self {
        self.welcome.daemon.pid = pid;
        self
    }
}

#[cfg(test)]
impl Update {
    pub fn envelope(self) -> Option<Envelope> {
        match self {
            Update::Event(envelope) => Some(envelope),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
