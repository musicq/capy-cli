//! Connecting to a thread's daemon, starting one when there is none (section 1.2).
//!
//! There is no coordination between clients beyond the thread's lock. A client that finds no daemon starts one; when
//! two do so at once, one daemon gets the lock and the other exits, and both clients end up connected to the first.
//! The same loop covers a daemon that is just exiting: it closes the connection before its welcome, and the client
//! goes around again. It also brings a client back whose connection broke ([`Redial`]).

use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use semver::Version;
use tokio::net::UnixStream;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::EXIT_TAKEN;
use super::files::RunInfo;
use super::token;
use crate::client::{self, Client, ConnectError, Connection, Dial, Dialling};
use crate::paths::Home;
use crate::proto::Hello;
use crate::thread::{Error, ThreadId, ThreadStore};
use crate::update;

/// How long starting and reaching a daemon may take in all
const DEADLINE: Duration = Duration::from_secs(10);
/// A thread that is locked while no daemon shows up for this long belongs to a capy without one
const NO_DAEMON: Duration = Duration::from_secs(1);
/// When to look again whether an outdated daemon has switched
const OUTDATED_RETRY: Duration = Duration::from_secs(2);
const FIRST_RETRY: Duration = Duration::from_millis(10);
const LAST_RETRY: Duration = Duration::from_millis(250);

/// Which thread to open, and how to start its daemon if there is none
#[derive(Debug, Clone)]
pub struct Target {
    pub id: ThreadId,
    /// It doesn't exist yet
    pub new: bool,
    /// The daemon's working directory: the thread's workspace root
    pub dir: PathBuf,
    pub exit_when_done: bool,
    /// What to start: this capy
    exe: PathBuf,
}

/// This executable: the real file, not a link the updater moves, so that the daemon is this version
fn own_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("couldn't start capy's background process: {e}"))?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

/// What to do about a daemon that is too old for this client. It becomes this client's version, but only when its turn
/// is over (section 4.3)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outdated {
    /// Give up, with the reason
    Refuse,
    /// Say so on stderr, once, and wait
    Announce,
    /// Wait. The user sees that there is no connection
    Wait,
}

impl Target {
    /// A new thread in the current directory
    pub fn new_thread() -> Result<Self, String> {
        Ok(Self {
            id: ThreadId::new(),
            new: true,
            dir: std::env::current_dir()
                .map_err(|e| format!("can't read the working directory: {e}"))?,
            exit_when_done: false,
            exe: own_exe()?,
        })
    }

    /// An existing thread, in the directory it was started in
    pub fn existing(store: &ThreadStore, id: ThreadId) -> Result<Self, String> {
        let meta = store
            .meta(id)
            .ok_or_else(|| format!("no thread {}", id.short()))?;
        let dir = meta.workspace_root;
        if !dir.is_dir() {
            return Err(format!(
                "the directory of thread {} is gone: {}",
                id.short(),
                dir.display()
            ));
        }
        Ok(Self {
            id,
            new: false,
            dir,
            exit_when_done: false,
            exe: own_exe()?,
        })
    }
}

/// Why there is no connection. The texts are for the user
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// No background process could be started, and nobody has the thread: it can run in this process instead
    /// (section 1.8)
    NoDaemon(String),
    /// Some process has the thread but doesn't let this client in
    Refused(String),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (OpenError::NoDaemon(problem) | OpenError::Refused(problem)) = self;
        f.write_str(problem)
    }
}

/// Connect to the process that hosts the thread, starting a daemon if there is none. The client finds its way back
/// when the connection breaks (client.rs)
pub async fn open(
    store: &ThreadStore,
    target: &Target,
    hello: &Hello,
    outdated: Outdated,
) -> Result<Client, OpenError> {
    match reach(store, target, hello, true, outdated).await {
        Ok(Some(connection)) => Ok(client(connection, store, target, hello)),
        Ok(None) => Err(OpenError::NoDaemon("nobody has the thread".to_string())),
        Err(problem) if store.is_live(target.id) => Err(OpenError::Refused(problem)),
        Err(problem) => Err(OpenError::NoDaemon(problem)),
    }
}

/// Connect to the process that hosts the thread. None: there is none
pub async fn join(
    store: &ThreadStore,
    target: &Target,
    hello: &Hello,
    outdated: Outdated,
) -> Result<Option<Client>, String> {
    let connection = reach(store, target, hello, false, outdated).await?;
    Ok(connection.map(|connection| client(connection, store, target, hello)))
}

fn client(connection: Connection, store: &ThreadStore, target: &Target, hello: &Hello) -> Client {
    let redial = Redial {
        store: store.clone(),
        target: target.clone(),
    };
    Client::new(connection, hello.clone(), Some(Box::new(redial)), None)
}

/// The way back to a thread: to the process that has it, or to a new daemon if that one is gone
struct Redial {
    store: ThreadStore,
    target: Target,
}

impl Dial for Redial {
    fn dial(&mut self, hello: Hello) -> Dialling<'_> {
        Box::pin(async move {
            let connection = reach(&self.store, &self.target, &hello, true, Outdated::Wait).await?;
            connection.ok_or_else(|| "nobody has the thread".to_string())
        })
    }
}

/// Connect, and with `start` start a daemon whenever nobody has the thread. None, only without `start`: nobody has it.
///
/// A process that replaces itself (closing with `reconnect`) keeps the lock and the socket, so this just connects
/// again. If the new version dies while it starts, the lock is free, and a fresh daemon takes over
async fn reach(
    store: &ThreadStore,
    target: &Target,
    hello: &Hello,
    start: bool,
    mut outdated: Outdated,
) -> Result<Option<Connection>, String> {
    let home = store.home();
    // The version this client can start, if it is one that capy installed: how that goes is recorded for the updater
    let version = update::version_at(home.root(), &target.exe);
    let mut started = Instant::now();
    let mut crashed = false;
    let mut retry = FIRST_RETRY;
    // The daemon this client started last, if it is still wanted
    let mut child: Option<Child> = None;
    let mut hidden_since: Option<Instant> = None;
    loop {
        match attempt(home, target.id, hello).await {
            Ok(Some(connection)) => {
                if child.is_some() {
                    note(home, &version, update::started).await;
                }
                return Ok(Some(connection));
            }
            Ok(None) => {}
            Err(Attempt::Outdated(message)) if outdated != Outdated::Refuse => {
                if outdated == Outdated::Announce {
                    crate::headless::say(format!("{message} Waiting for it (Ctrl+C to give up)"));
                    outdated = Outdated::Wait;
                }
                tokio::time::sleep(OUTDATED_RETRY).await;
                started = Instant::now();
                continue;
            }
            Err(Attempt::Outdated(problem) | Attempt::Failed(problem)) => return Err(problem),
        }
        // A thread that is locked while no daemon shows up is hosted by a capy that doesn't listen. Not while the daemon
        // from here runs: then it is that one, which can take seconds on a busy disk. If it isn't, it ends by itself
        let live = store.is_live(target.id);
        let ended = child.as_mut().map(Child::exited);
        let is_ours = matches!(ended, Some(None));
        if live && !is_ours && RunInfo::read(home, target.id).is_none() {
            let since = *hidden_since.get_or_insert_with(Instant::now);
            if since.elapsed() > NO_DAEMON {
                return Err(Error::Locked(target.id).to_string());
            }
        } else {
            hidden_since = None;
        }
        match ended {
            None if live => {}
            None if !start => return Ok(None),
            None => child = Some(Child::start(home, target)?),
            Some(None) => {}
            Some(Some(Exit { code, problem })) => match code {
                // Someone else was faster, or it came up and left again before this client reached it. Whoever has the
                // thread now answers in a moment; if nobody does, the next round starts another daemon
                Some(code) if code == 0 || code == i32::from(EXIT_TAKEN) => child = None,
                _ if !problem.is_empty() => return Err(problem),
                // It died without a word. Once can be bad luck
                _ => {
                    note(home, &version, update::start_failed).await;
                    if crashed {
                        let way_back = update::way_back(home.root());
                        return Err(way_back.unwrap_or_else(|| {
                            format!(
                                "capy's background process stopped while starting (see {})",
                                home.daemon_log().display()
                            )
                        }));
                    }
                    crashed = true;
                    child = None;
                }
            },
        }
        if started.elapsed() > DEADLINE {
            let short = target.id.short();
            return Err(match RunInfo::read(home, target.id) {
                Some(info) if store.is_live(target.id) => format!(
                    "the process running thread {short} (pid {}) doesn't answer. To end it: capy threads stop {short} --force",
                    info.pid
                ),
                _ => format!(
                    "capy's background process for thread {short} doesn't answer (see {})",
                    home.daemon_log().display()
                ),
            });
        }
        let quiet = child.as_ref().map(|child| child.quiet.clone());
        let quiet = async {
            match quiet {
                Some(quiet) => quiet.notified().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = quiet => retry = FIRST_RETRY,
            () = tokio::time::sleep(retry) => retry = (retry * 2).min(LAST_RETRY),
        }
    }
}

/// Tell the updater how the start of an installed version went
async fn note(home: &Home, version: &Option<Version>, how: fn(&Path, &Version)) {
    if let Some(version) = version.clone() {
        let home = home.root().to_path_buf();
        let _ = tokio::task::spawn_blocking(move || how(&home, &version)).await;
    }
}

/// Why trying again at once doesn't help. The texts are for the user
enum Attempt {
    /// The daemon is too old for this client, but switches to its version when idle
    Outdated(String),
    Failed(String),
}

impl From<String> for Attempt {
    fn from(problem: String) -> Self {
        Attempt::Failed(problem)
    }
}

/// Connect to a thread's process if there is one. None: nobody is listening, or whoever is was about to exit
pub(super) async fn connect(
    home: &Home,
    id: ThreadId,
    hello: &Hello,
) -> Result<Option<Connection>, String> {
    let connected = attempt(home, id, hello).await;
    connected.map_err(|(Attempt::Outdated(problem) | Attempt::Failed(problem))| problem)
}

async fn attempt(home: &Home, id: ThreadId, hello: &Hello) -> Result<Option<Connection>, Attempt> {
    // The daemon's own record first: it may have started with another XDG_RUNTIME_DIR
    let socket = match RunInfo::read(home, id) {
        Some(info) => info.socket,
        None => home.socket_path(id).map_err(|e| e.to_string())?,
    };
    let stream = match UnixStream::connect(&socket).await {
        Ok(stream) => stream,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return Err(format!("can't open {}: {e}", socket.display()).into());
        }
        Err(_) => return Ok(None),
    };
    // What the user types goes to whoever listens here: only to their own processes
    match stream.peer_cred() {
        Ok(peer) if peer.uid() == crate::paths::effective_uid() => {}
        Ok(_) => return Err(format!("{} belongs to another user", socket.display()).into()),
        // Already closed again
        Err(_) => return Ok(None),
    }
    let hello = Hello {
        token: token::read(home),
        ..hello.clone()
    };
    match client::handshake(stream, &hello).await {
        Ok(connection) => Ok(Some(connection)),
        Err(ConnectError::Closed) => Ok(None),
        Err(ConnectError::Incompatible {
            message,
            will_upgrade: true,
        }) => Err(Attempt::Outdated(message)),
        Err(e) => Err(Attempt::Failed(e.to_string())),
    }
}

/// A daemon this client started
struct Child {
    /// Told once, when it closes its stdout: it is ready then, or gone. A Notify remembers it if nobody waits yet
    quiet: Arc<Notify>,
    ended: mpsc::Receiver<Exit>,
    exit: Option<Exit>,
}

#[derive(Debug, Clone)]
struct Exit {
    code: Option<i32>,
    /// What it wrote before it was ready: why it couldn't start
    problem: String,
}

impl Child {
    fn start(home: &Home, target: &Target) -> Result<Self, String> {
        let failed = |e: io::Error| format!("couldn't start capy's background process: {e}");
        let mut command = Command::new(&target.exe);
        command
            .arg("daemon")
            .args(["--thread", &target.id.to_string()])
            .current_dir(&target.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(super::log::open(home).map_or_else(|_| Stdio::null(), Stdio::from));
        if target.new {
            command.arg("--new");
        }
        if target.exit_when_done {
            command.arg("--exit-when-done");
        }
        let mut child = crate::start::spawn(&mut command).map_err(failed)?;
        let (ended, exit) = mpsc::channel();
        let quiet = Arc::new(Notify::new());
        let closed = quiet.clone();
        // Reaps the daemon when it exits before this client does, so it leaves no zombie. The daemon closes its
        // stdout when it is ready
        std::thread::spawn(move || {
            let mut problem = String::new();
            if let Some(stdout) = child.stdout.take() {
                let _ = stdout.take(64 * 1024).read_to_string(&mut problem);
            }
            closed.notify_one();
            let code = child.wait().ok().and_then(|status| status.code());
            let _ = ended.send(Exit {
                code,
                problem: problem.trim().to_string(),
            });
        });
        Ok(Self {
            quiet,
            ended: exit,
            exit: None,
        })
    }

    /// How it ended, if it did
    fn exited(&mut self) -> Option<Exit> {
        if self.exit.is_none() {
            self.exit = self.ended.try_recv().ok();
        }
        self.exit.clone()
    }
}

#[cfg(test)]
mod tests;
