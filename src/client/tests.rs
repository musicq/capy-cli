//! How a client survives its connection: against real sessions through a pipe that breaks, and against a daemon played
//! by the test, line by line. (Real daemons that die are in tests/thin_client.rs.)

use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;

use serde_json::json;
use tokio::io::{AsyncReadExt, DuplexStream, ReadHalf, WriteHalf};

use super::*;
use crate::llm::{self, scripted};
use crate::prompt::SessionPrompt;
use crate::proto::{CAPABILITIES, PROTOCOL, RequestIn};
use crate::session::{Attach, Config, Outcome, Response, TurnSend};
use crate::skills::SkillCatalog;
use crate::thread::ThreadId;

const SOON: Duration = Duration::from_secs(20);

fn session(script: &[serde_json::Value]) -> (Handle, &'static llm::Model) {
    let script: Vec<String> = script.iter().map(|line| line.to_string()).collect();
    let model = Box::leak(Box::new(scripted::model(&script.join("\n")).unwrap()));
    let mut config = Config::new(
        &llm::REGISTRY,
        SessionPrompt::capture().unwrap(),
        SkillCatalog::default(),
    );
    config.model = model;
    config.effort = None;
    let session = Session::spawn(config, &tokio::runtime::Handle::current());
    (session, model)
}

fn message(id: &str, text: &str) -> Command {
    Command::TurnSend(TurnSend {
        client_msg_id: Some(id.to_string()),
        ..TurnSend::text(text)
    })
}

async fn soon<T>(what: impl Future<Output = T>) -> T {
    tokio::time::timeout(SOON, what).await.expect("in time")
}

// ---------------------------------------------------------------------------------------------------------------
// A pipe that breaks

/// How many bytes a connection still carries in each direction before it breaks
#[derive(Clone)]
struct Budget {
    up: Arc<AtomicUsize>,
    down: Arc<AtomicUsize>,
}

impl Budget {
    fn new(up: usize, down: usize) -> Self {
        Self {
            up: Arc::new(up.into()),
            down: Arc::new(down.into()),
        }
    }
}

async fn pump(
    mut from: ReadHalf<DuplexStream>,
    mut to: WriteHalf<DuplexStream>,
    budget: Arc<AtomicUsize>,
) {
    let mut buffer = [0; 1024];
    while let Ok(read @ 1..) = from.read(&mut buffer).await {
        let left = budget.load(Ordering::SeqCst);
        let passed = read.min(left);
        if to.write_all(&buffer[..passed]).await.is_err() {
            break;
        }
        budget.store(left - passed, Ordering::SeqCst);
        if left == passed {
            break;
        }
    }
}

/// Connect to the session through a pipe with this budget
fn pipe(session: &Handle, budget: Budget) -> DuplexStream {
    let (ours, near) = tokio::io::duplex(1 << 16);
    let (far, theirs) = tokio::io::duplex(1 << 16);
    let options = conn::Options::socket(SOON, None, None);
    tokio::spawn(conn::serve(theirs, session.clone(), options));
    tokio::spawn(async move {
        let (from_client, to_client) = tokio::io::split(near);
        let (from_daemon, to_daemon) = tokio::io::split(far);
        tokio::select! {
            () = pump(from_client, to_daemon, budget.up) => {}
            () = pump(from_daemon, to_client, budget.down) => {}
        }
    });
    ours
}

/// Dials the session again, first over connections with these budgets
struct Again {
    session: Handle,
    budgets: Vec<Budget>,
}

impl Dial for Again {
    fn dial(&mut self, hello: Hello) -> Dialling<'_> {
        Box::pin(async move {
            loop {
                let budget = self.budgets.pop();
                let budget = budget.unwrap_or(Budget::new(usize::MAX, usize::MAX));
                match handshake(pipe(&self.session, budget), &hello).await {
                    Ok(connection) => return Ok(connection),
                    Err(ConnectError::Closed) => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
        })
    }
}

/// One turn with a tool call, over a connection that breaks after so many bytes, and a second one that breaks too.
/// Returns how often the client reconnected
async fn a_turn_over(up: usize, down: usize) -> usize {
    let (session, model) = session(&[
        json!({"events": [
            {"text": "Let me "}, {"text": "look."},
            {"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": "echo hi"}}},
        ]}),
        json!({"events": [{"text": "It says "}, {"text": "hi."}]}),
    ]);
    let first = Budget::new(usize::MAX, usize::MAX);
    let connection = handshake(pipe(&session, first.clone()), &Hello::tui())
        .await
        .unwrap();
    first.up.store(up, Ordering::SeqCst);
    first.down.store(down, Ordering::SeqCst);
    let again = Again {
        session: session.clone(),
        budgets: vec![Budget::new(up.saturating_mul(2), down.saturating_mul(2))],
    };
    let mut client = Client::new(connection, Hello::tui(), Some(Box::new(again)), None);
    let reply = soon(client.request(message("m1", "what's here?"))).await;
    assert_eq!(reply, Ok(Response::Turn { turn: 1 }), "{up}/{down}");

    let mut seqs = Vec::new();
    let mut messages = 0;
    let mut restored = 0;
    loop {
        match soon(client.updates.recv()).await.expect("the link lives") {
            Update::Event(envelope) => {
                seqs.extend(envelope.seq);
                match envelope.event {
                    Event::UserMessage { .. } => messages += 1,
                    Event::TurnEnded { outcome, .. } => {
                        assert_eq!(outcome, Outcome::Completed);
                        break;
                    }
                    _ => {}
                }
            }
            Update::Reconnecting => {}
            Update::Restored(back) => {
                assert!(!back.respawned && !back.reset);
                restored += 1;
            }
            Update::Down(down) => panic!("{down:?}"),
        }
    }
    assert_eq!(messages, 1, "{up}/{down}");
    assert_eq!(scripted::consumed(model), 2, "{up}/{down}");
    let all: Vec<u64> = (seqs[0]..).take(seqs.len()).collect();
    assert_eq!(seqs, all, "{up}/{down}");
    assert!(seqs[0] <= 1 && seqs.len() >= 6, "{seqs:?}");
    restored
}

/// Wherever the connection breaks, the client ends up with every event once, and the message arrives once
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_may_break_after_any_byte() {
    let all = usize::MAX;
    assert_eq!(a_turn_over(all, all).await, 0);
    let cuts = (1..200)
        .step_by(23)
        .map(|up| (up, all))
        .chain((1..2400).step_by(61).map(|down| (all, down)));
    let mut reconnected = 0;
    for (up, down) in cuts {
        reconnected += a_turn_over(up, down).await.min(1);
    }
    assert!(reconnected > 20, "the cuts hit: {reconnected}");
}

// ---------------------------------------------------------------------------------------------------------------
// A daemon played by the test

/// Dials the test: it gets the other end of each connection
struct Phone {
    calls: mpsc::UnboundedSender<DuplexStream>,
    /// Dialling fails with this
    broken: Arc<Mutex<Option<String>>>,
}

impl Dial for Phone {
    fn dial(&mut self, hello: Hello) -> Dialling<'_> {
        Box::pin(async move {
            if let Some(problem) = self.broken.lock().unwrap().clone() {
                return Err(problem);
            }
            let (ours, theirs) = tokio::io::duplex(1 << 16);
            self.calls.send(theirs).unwrap();
            handshake(ours, &hello).await.map_err(|e| e.to_string())
        })
    }
}

struct Daemon {
    calls: mpsc::UnboundedReceiver<DuplexStream>,
    broken: Arc<Mutex<Option<String>>>,
    snapshot: Snapshot,
    pid: u32,
}

/// The daemon's end of one connection
struct Wire {
    frames: FrameReader<ReadHalf<DuplexStream>>,
    write: WriteHalf<DuplexStream>,
    hello: Hello,
}

impl Daemon {
    /// A daemon whose thread is at `last_seq`, and a client connected to it
    async fn start(last_seq: Option<u64>) -> (Self, Client, Wire) {
        let (session, _) = session(&[]);
        let attached = session.attach(Attach {
            resume_after: None,
            replay: false,
            approvals: false,
            queue: 8,
        });
        let mut snapshot = attached.await.unwrap().snapshot.clone();
        snapshot.thread_id = Some(ThreadId::new());
        snapshot.last_seq = last_seq;
        let (sender, calls) = mpsc::unbounded_channel();
        let broken = Arc::new(Mutex::new(None));
        let mut phone = Phone {
            calls: sender,
            broken: broken.clone(),
        };
        let mut daemon = Self {
            calls,
            broken,
            snapshot,
            pid: 100,
        };
        let (connection, wire) = tokio::join!(phone.dial(Hello::tui()), daemon.answer(&[]));
        let client = Client::new(
            connection.unwrap(),
            Hello::tui(),
            Some(Box::new(phone)),
            None,
        );
        (daemon, client, wire)
    }

    /// Take the next connection and welcome the client
    async fn answer(&mut self, replay: &[Envelope]) -> Wire {
        let (read, write) = tokio::io::split(soon(self.calls.recv()).await.unwrap());
        let mut frames = FrameReader::new(read, proto::MAX_INBOUND);
        let line = soon(frames.next()).await.unwrap().unwrap();
        let FromClient::Hello(hello) = serde_json::from_slice(&line).unwrap();
        let mut wire = Wire {
            frames,
            write,
            hello,
        };
        let welcome = FromDaemon::Welcome(Box::new(Welcome {
            protocol: PROTOCOL.max,
            daemon: DaemonInfo {
                version: "9.9.9".into(),
                pid: self.pid,
            },
            capabilities: CAPABILITIES.iter().map(|c| c.to_string()).collect(),
            thread: self.snapshot.clone(),
        }));
        wire.line(&proto::encode(&welcome)).await;
        for envelope in replay {
            wire.line(&proto::encode(envelope)).await;
        }
        wire.event(None, Event::Synced { turn: None }).await;
        wire
    }

    fn breaks(&self, problem: Option<&str>) {
        *self.broken.lock().unwrap() = problem.map(str::to_string);
    }
}

impl Wire {
    async fn line(&mut self, line: &[u8]) {
        // The client may have gone away already
        let _ = self.write.write_all(line).await;
    }

    async fn event(&mut self, seq: Option<u64>, event: Event) {
        self.line(&proto::encode(&Envelope { seq, event })).await;
    }

    async fn closing(&mut self, reason: &str, reconnect: bool) {
        // As a daemon of another version may write it
        let line = json!({"event": "closing", "data": {"reason": reason, "reconnect": reconnect}});
        self.line(format!("{line}\n").as_bytes()).await;
    }

    async fn request(&mut self) -> RequestIn {
        let line = soon(self.frames.next()).await.unwrap().unwrap();
        proto::parse_request(&line).unwrap().unwrap()
    }

    async fn reply(&mut self, id: u64, result: CommandResult) {
        self.line(&proto::reply(id, &result)).await;
    }
}

fn notice(seq: u64) -> Envelope {
    Envelope {
        seq: Some(seq),
        event: Event::Notice {
            level: session::Level::Info,
            show: session::Show::Message,
            text: format!("notice {seq}"),
        },
    }
}

async fn update(client: &mut Client) -> Update {
    soon(client.updates.recv()).await.expect("the link lives")
}

async fn restored(client: &mut Client) -> Restored {
    assert_eq!(update(client).await, Update::Reconnecting);
    match update(client).await {
        Update::Restored(restored) => *restored,
        other => panic!("{other:?}"),
    }
}

const SYNCED: Update = Update::Event(Envelope {
    seq: None,
    event: Event::Synced { turn: None },
});

#[tokio::test]
async fn a_daemon_that_replaces_itself_gets_its_clients_and_their_requests_back() {
    let (mut daemon, mut client, mut wire) = Daemon::start(Some(4)).await;
    wire.event(Some(5), notice(5).event).await;
    assert_eq!(update(&mut client).await, Update::Event(notice(5)));
    let mut sent = client.start(&message("m1", "hello")).unwrap();
    let called_off = client.start(&Command::Ping).unwrap();
    let shutdown = client
        .start(&Command::DaemonShutdown { force: false })
        .unwrap();
    let first = wire.request().await;
    let upgrading = CommandError::new(ErrorCode::Upgrading, "a moment");
    wire.reply(first.id, Err(upgrading)).await;
    wire.request().await;
    wire.request().await;
    drop(called_off);
    let mut taken = client.start(&Command::DaemonStatus).unwrap();
    let late = wire.request().await;
    wire.closing("upgrade", true).await;
    // It had been handled before the end began
    wire.reply(late.id, Ok(Response::Turn { turn: 2 })).await;
    let reply = soon(async {
        loop {
            if let Some(reply) = taken.try_take() {
                break reply;
            }
            tokio::task::yield_now().await;
        }
    });
    assert_eq!(reply.await, Ok(Response::Turn { turn: 2 }));
    drop(wire);

    // The new version answers at the same socket, as the same process
    daemon.snapshot.last_seq = Some(6);
    let mut wire = daemon.answer(&[notice(5), notice(6)]).await;
    assert_eq!(wire.hello.resume_after, Some(5));
    let back = restored(&mut client).await;
    assert!(!back.respawned && !back.reset);
    assert_eq!(back.daemon.version, "9.9.9");
    // Only what it missed, although the daemon sent more
    assert_eq!(update(&mut client).await, Update::Event(notice(6)));
    assert_eq!(update(&mut client).await, SYNCED);
    let again = wire.request().await;
    assert_eq!(again.id, first.id);
    assert_eq!(again.command, Ok(message("m1", "hello")));
    wire.reply(again.id, Ok(Response::Turn { turn: 3 })).await;
    let reply = soon(client.wait(&mut sent, SOON)).await;
    assert_eq!(reply, Some(Ok(Response::Turn { turn: 3 })));
    // A shutdown was meant for the process that is gone, and nobody waits for the ping
    assert!(soon(shutdown.0).await.is_err());
    let next = client.start(&Command::Ping).unwrap();
    let request = wire.request().await;
    assert_eq!(request.id, late.id + 1);
    drop(next);
}

#[tokio::test]
async fn a_request_refused_by_an_upgrade_that_is_called_off_is_repeated() {
    let (_daemon, client, mut wire) = Daemon::start(None).await;
    let mut sent = client.start(&message("m1", "hello")).unwrap();
    for _ in 0..2 {
        let request = wire.request().await;
        let refusal = CommandError::new(ErrorCode::Upgrading, "a moment");
        wire.reply(request.id, Err(refusal)).await;
    }
    let request = wire.request().await;
    wire.reply(request.id, Ok(Response::Turn { turn: 1 })).await;
    let reply = soon(client.wait(&mut sent, SOON)).await;
    assert_eq!(reply, Some(Ok(Response::Turn { turn: 1 })));
}

#[tokio::test]
async fn a_stopped_thread_stays_stopped_until_it_is_wanted() {
    let (mut daemon, mut client, mut wire) = Daemon::start(Some(4)).await;
    let mut sent = client.start(&Command::Ping).unwrap();
    wire.request().await;
    wire.closing("shutdown", false).await;
    drop(wire);
    let stopped = Down::Stopped(ClosingReason::Shutdown);
    assert_eq!(update(&mut client).await, Update::Down(stopped));
    // Whoever still waits is told, if only because the connection is gone
    let reply = loop {
        if let Some(reply) = client.wait(&mut sent, SOON).await {
            break reply;
        }
        tokio::task::yield_now().await;
    };
    assert_eq!(reply.unwrap_err().code, ErrorCode::Closed);
    assert!(daemon.calls.try_recv().is_err());

    // It can't be started: the request says why, and the next one tries again
    daemon.breaks(Some("no more processes"));
    let error = soon(client.request(Command::Ping)).await.unwrap_err();
    assert_eq!(error.message, "no more processes");
    assert_eq!(update(&mut client).await, Update::Reconnecting);
    let failed = Down::Failed("no more processes".into());
    assert_eq!(update(&mut client).await, Update::Down(failed));

    daemon.breaks(None);
    daemon.pid = 101;
    let _sent = client.start(&message("m2", "go on")).unwrap();
    let mut wire = daemon.answer(&[]).await;
    assert_eq!(wire.hello.resume_after, Some(4));
    let back = restored(&mut client).await;
    assert!(back.respawned && !back.reset);
    assert_eq!(wire.request().await.command, Ok(message("m2", "go on")));
}

#[tokio::test]
async fn a_thread_that_lost_its_end_is_shown_anew() {
    let (mut daemon, mut client, wire) = Daemon::start(Some(9)).await;
    drop(wire);
    daemon.pid = 101;
    daemon.snapshot.last_seq = Some(2);
    let wire = daemon.answer(&[]).await;
    assert_eq!(wire.hello.resume_after, Some(9));
    let wire = daemon.answer(&[notice(1), notice(2)]).await;
    assert_eq!(wire.hello.resume_after, None);
    let back = restored(&mut client).await;
    assert!(back.respawned && back.reset);
    assert_eq!(update(&mut client).await, Update::Event(notice(1)));
    assert_eq!(update(&mut client).await, Update::Event(notice(2)));
    assert_eq!(update(&mut client).await, SYNCED);
}

#[tokio::test]
async fn an_unsaved_conversation_is_gone_with_its_process() {
    let (mut daemon, mut client, wire) = Daemon::start(Some(9)).await;
    drop(wire);
    daemon.snapshot.thread_id = None;
    daemon.snapshot.last_seq = None;
    let _wire = daemon.answer(&[]).await;
    assert_eq!(update(&mut client).await, Update::Reconnecting);
    assert_eq!(update(&mut client).await, Update::Down(Down::Gone));
    let error = soon(client.request(Command::Ping)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Closed);
    assert_eq!(soon(client.updates.recv()).await, None);
}

#[tokio::test]
async fn a_daemon_that_crashes_again_and_again_is_given_up_on() {
    let (mut daemon, mut client, wire) = Daemon::start(Some(1)).await;
    drop(wire);
    for _ in 1..MAX_UNSETTLED {
        drop(daemon.answer(&[]).await);
        restored(&mut client).await;
        assert_eq!(update(&mut client).await, SYNCED);
    }
    let failed = Down::Failed("the connection to this thread keeps breaking".into());
    assert_eq!(update(&mut client).await, Update::Down(failed));
    // Until someone wants it
    let _sent = client.start(&Command::Ping).unwrap();
    let mut wire = daemon.answer(&[]).await;
    restored(&mut client).await;
    assert_eq!(wire.request().await.command, Ok(Command::Ping));
}
