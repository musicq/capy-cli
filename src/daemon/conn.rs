//! One client's connection: the handshake, the replay, then requests in and events out, over any byte stream.
//!
//! One task per connection does all of it. The session never waits for this task: events pile up in the client's own
//! bounded queue, and a client that falls too far behind, or doesn't take a write for a while, is dropped
//! (section 4.6). It loses nothing durable: it can attach again and resume from its last seq.
//!
//! Requests are handled one at a time, in order. Before a reply goes out, the events the session queued while
//! handling that request do, so a client that has the reply has seen its effects.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::error::TryRecvError;

use super::token;
use super::upgrade::{self, Upgrades};
use crate::proto::{
    self, CAPABILITIES, DaemonInfo, FrameReader, FromClient, FromDaemon, Hello, Incompatible,
    PROTOCOL, Range, Welcome,
};
use crate::session::{
    Attach, Attached, ClosingReason, Command, CommandResult, Envelope, Event, Handle, Level,
    Response, Show, State,
};

/// How long a new connection has to say hello
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Events a client may be behind before it is dropped
const QUEUE: usize = 4096;
/// Lines are gathered up to this size before they are written
const BATCH: usize = 64 * 1024;

/// How a connection treats its client
#[derive(Clone)]
pub struct Options {
    pub protocol: Range,
    pub queue: usize,
    /// Drop the client when a write makes no progress for this long
    pub write_timeout: Option<Duration>,
    /// Where a daemon hears which versions its clients have. None: this process can't be upgraded
    pub upgrades: Option<Upgrades>,
    /// What the client has to show (token.rs)
    pub token: Option<String>,
}

impl Options {
    /// A client in this process: it always reads, so it is never dropped
    pub fn embedded() -> Self {
        Self {
            protocol: PROTOCOL,
            queue: tokio::sync::Semaphore::MAX_PERMITS,
            write_timeout: None,
            upgrades: None,
            token: None,
        }
    }

    /// A client on a socket
    pub fn socket(
        write_timeout: Duration,
        upgrades: Option<Upgrades>,
        token: Option<String>,
    ) -> Self {
        Self {
            protocol: PROTOCOL,
            queue: QUEUE,
            write_timeout: Some(write_timeout),
            upgrades,
            token,
        }
    }
}

/// Serve one client until it leaves, the session ends or it is dropped
pub async fn serve<S>(stream: S, session: Handle, options: Options)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (read, write) = tokio::io::split(stream);
    let mut frames = FrameReader::new(read, proto::MAX_INBOUND);
    let mut out = Writer {
        write,
        buffer: Vec::new(),
        timeout: options.write_timeout,
    };
    let hello = match tokio::time::timeout(HELLO_TIMEOUT, frames.next()).await {
        // Gone without a word: a probe
        Ok(Ok(None)) => return,
        Ok(Ok(Some(line))) => match serde_json::from_slice(&line) {
            Ok(FromClient::Hello(hello)) => hello,
            Err(e) => return tracing::warn!("a connection without a valid hello: {e}"),
        },
        Ok(Err(e)) => return tracing::warn!("a connection failed before its hello: {e}"),
        Err(_) => return tracing::warn!("a connection never said hello"),
    };
    let who = format!(
        "{} client, capy {}",
        clean(&hello.client.kind),
        clean(&hello.client.version)
    );
    // Before anything a client can cause: a daemon would also become the version of one that is refused
    if let Some(token) = &options.token
        && !token::is_right(token, hello.token.as_deref())
    {
        tracing::warn!("{who}: without the token");
        let busy = session.status().borrow().state != State::Idle;
        let refusal = Incompatible::without_token(options.protocol, busy);
        out.push(proto::encode(&FromDaemon::Incompatible(refusal)));
        let _ = out.flush().await;
        return;
    }
    let Some(protocol) = options.protocol.common(hello.protocol) else {
        tracing::warn!("{who}: no common protocol version ({:?})", hello.protocol);
        let busy = session.status().borrow().state != State::Idle;
        let upgrades = options.upgrades.as_ref();
        let will_upgrade = upgrades.is_some_and(|upgrades| upgrades.refused(&hello.client));
        let refusal = Incompatible::new(options.protocol, hello.protocol, busy, will_upgrade);
        out.push(proto::encode(&FromDaemon::Incompatible(refusal)));
        let _ = out.flush().await;
        return;
    };
    let _present = options.upgrades.as_ref().map(|u| u.arrived(&hello.client));
    let attach = attach(&hello, options.queue);
    // None: the session is ending. The client sees the connection close before a welcome and tries again
    let Some(mut attached) = session.attach(attach).await else {
        return;
    };
    tracing::info!("{who}: attached");
    let upgrades = options.upgrades.as_ref();
    let ended = match greet(&mut out, &mut attached, protocol, upgrades.is_some()).await {
        Ok(()) => exchange(&mut frames, &mut out, &mut attached, &session, upgrades).await,
        Err(e) => Err(e),
    };
    match ended {
        Ok(why) => tracing::info!("{who}: {why}"),
        Err(e) => tracing::info!("{who}: disconnected: {e}"),
    }
}

fn attach(hello: &Hello, queue: usize) -> Attach {
    Attach {
        resume_after: hello.resume_after,
        replay: hello.replay,
        approvals: hello.can_approve(),
        queue,
    }
}

/// What a client calls itself goes into the log: keep it short and on one line
fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_graphic())
        .take(32)
        .collect()
}

/// welcome, the replay, synced
async fn greet<W: AsyncWrite + Unpin>(
    out: &mut Writer<W>,
    attached: &mut Attached,
    protocol: u32,
    upgrades: bool,
) -> io::Result<()> {
    let capabilities = CAPABILITIES.iter().copied();
    let capabilities = capabilities.chain(upgrades.then_some(upgrade::CAPABILITY));
    out.push(proto::encode(&FromDaemon::Welcome(Box::new(Welcome {
        protocol,
        daemon: DaemonInfo::this(),
        capabilities: capabilities.map(str::to_string).collect(),
        thread: attached.snapshot.clone(),
    }))));
    for envelope in std::mem::take(&mut attached.replay) {
        out.event(&envelope);
        if out.is_full() {
            out.flush().await?;
        }
    }
    out.event(&Envelope {
        seq: None,
        event: attached.synced.clone(),
    });
    out.flush().await
}

/// Requests in, replies and events out. Says how the connection ended
async fn exchange<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    frames: &mut FrameReader<R>,
    out: &mut Writer<W>,
    attached: &mut Attached,
    session: &Handle,
    upgrades: Option<&Upgrades>,
) -> io::Result<&'static str> {
    enum Next {
        Event(Option<Arc<Envelope>>),
        Line(io::Result<Option<Vec<u8>>>),
    }
    // The queue ends after `closing` when the session ends, and without it when this client was dropped
    let mut closing = false;
    loop {
        let next = tokio::select! {
            event = attached.events.recv() => Next::Event(event),
            line = frames.next() => Next::Line(line),
        };
        match next {
            Next::Event(Some(envelope)) => {
                closing |= out.event(&envelope);
                closing |= drain(out, attached).await?;
                out.flush().await?;
            }
            Next::Event(None) if closing => return Ok("the session ended"),
            Next::Event(None) if session.is_closed() => return Ok("the session crashed"),
            Next::Event(None) => {
                out.event(&Envelope {
                    seq: None,
                    event: Event::Closing {
                        reason: ClosingReason::Lagged,
                        reconnect: true,
                    },
                });
                out.flush().await?;
                return Ok("dropped, it read too slowly");
            }
            Next::Line(Ok(None)) => return Ok("left"),
            Next::Line(Err(e)) => return Err(e),
            Next::Line(Ok(Some(line))) => {
                let request = proto::parse_request(&line)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                let Some(request) = request else {
                    tracing::debug!("ignored a message that isn't a request");
                    continue;
                };
                let result = match request.command {
                    Ok(command) => answer(command, session, upgrades).await,
                    Err(e) => Err(e),
                };
                closing |= drain(out, attached).await?;
                out.push(proto::reply(request.id, &result));
                out.flush().await?;
            }
        }
    }
}

/// The session answers, except for what concerns the process it is in
async fn answer(command: Command, session: &Handle, upgrades: Option<&Upgrades>) -> CommandResult {
    let Some(upgrades) = upgrades else {
        return session.request(command).await;
    };
    if let Command::DaemonUpgrade {
        exe,
        allow_downgrade,
    } = &command
    {
        return upgrades.request(exe, *allow_downgrade);
    }
    let mut result = session.request(command).await;
    if let Ok(Response::Status(status)) = &mut result {
        status.upgrade = upgrades.pending();
    }
    result
}

/// Write what is queued already. True if `closing` was among it
async fn drain<W: AsyncWrite + Unpin>(
    out: &mut Writer<W>,
    attached: &mut Attached,
) -> io::Result<bool> {
    let mut closing = false;
    loop {
        match attached.events.try_recv() {
            Ok(envelope) => closing |= out.event(&envelope),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => return Ok(closing),
        }
        if out.is_full() {
            out.flush().await?;
        }
    }
}

struct Writer<W> {
    write: W,
    buffer: Vec<u8>,
    timeout: Option<Duration>,
}

impl<W: AsyncWrite + Unpin> Writer<W> {
    fn push(&mut self, line: Vec<u8>) {
        self.buffer.extend_from_slice(&line);
    }

    /// Queue an event's line. True for `closing`, the last one of a session
    fn event(&mut self, envelope: &Envelope) -> bool {
        let line = proto::encode(envelope);
        if line.len() > proto::MAX_OUTBOUND {
            // The client would have to give up on the connection. Leave this one out and say so
            tracing::warn!("left out an event of {} bytes", line.len());
            self.push(proto::encode(&Envelope {
                seq: envelope.seq,
                event: Event::Notice {
                    level: Level::Warn,
                    show: Show::Message,
                    text: "⚠ Something here is too large to show".to_string(),
                },
            }));
        } else {
            self.push(line);
        }
        matches!(envelope.event, Event::Closing { .. })
    }

    fn is_full(&self) -> bool {
        self.buffer.len() >= BATCH
    }

    /// Write everything gathered. Fails when the client takes nothing for the timeout
    async fn flush(&mut self) -> io::Result<()> {
        let mut rest = &self.buffer[..];
        while !rest.is_empty() {
            let write = self.write.write(rest);
            let written = match self.timeout {
                None => write.await?,
                Some(limit) => tokio::time::timeout(limit, write)
                    .await
                    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "it stopped reading"))??,
            };
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            rest = &rest[written..];
        }
        self.buffer.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests;
