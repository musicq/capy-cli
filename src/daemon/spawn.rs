//! Connecting to a thread's daemon, starting one when there is none (section 1.2).
//!
//! There is no coordination between clients beyond the thread's lock. A client that finds no daemon starts one; when
//! two do so at once, one daemon gets the lock and the other exits, and both clients end up connected to the first.
//! The same loop covers a daemon that is just exiting: it closes the connection before its welcome, and the client
//! goes around again.

use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use tokio::net::UnixStream;
use tokio::time::Instant;

use super::EXIT_TAKEN;
use super::files::RunInfo;
use crate::client::{self, Client, ConnectError};
use crate::paths::Home;
use crate::proto::Hello;
use crate::thread::{Error, ThreadId, ThreadStore};

/// How long starting and reaching a daemon may take in all
const DEADLINE: Duration = Duration::from_secs(10);
/// A thread that is locked while no daemon shows up for this long belongs to a capy without one
const NO_DAEMON: Duration = Duration::from_secs(1);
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
}

impl Target {
    /// A new thread in the current directory
    pub fn new_thread() -> io::Result<Self> {
        Ok(Self {
            id: ThreadId::new(),
            new: true,
            dir: std::env::current_dir()?,
            exit_when_done: false,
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
        })
    }
}

/// Connect to the thread's daemon, starting it if needed. The error is for the user
pub async fn open(store: &ThreadStore, target: &Target, hello: &Hello) -> Result<Client, String> {
    let home = store.home();
    let started = Instant::now();
    let mut retry = FIRST_RETRY;
    // The daemon this client started last, if it is still wanted
    let mut child: Option<Child> = None;
    let mut taken_since: Option<Instant> = None;
    loop {
        if let Some(client) = connect(home, target.id, hello).await? {
            return Ok(client);
        }
        match child.as_mut().map(Child::exited) {
            None => child = Some(Child::start(home, target)?),
            Some(None) => {}
            Some(Some(Exit { code, problem })) => match code {
                Some(code) if code == i32::from(EXIT_TAKEN) => {
                    if !store.is_live(target.id) {
                        // Whoever had it is gone again
                        child = None;
                        taken_since = None;
                    } else if RunInfo::read(home, target.id).is_none() {
                        let since = *taken_since.get_or_insert_with(Instant::now);
                        if since.elapsed() > NO_DAEMON {
                            return Err(Error::Locked(target.id).to_string());
                        }
                    }
                }
                // It came up and left again before this client reached it
                Some(0) => child = None,
                _ if !problem.is_empty() => return Err(problem),
                _ => {
                    return Err(format!(
                        "capy's background process stopped while starting (see {})",
                        home.daemon_log().display()
                    ));
                }
            },
        }
        if started.elapsed() > DEADLINE {
            let pid = RunInfo::read(home, target.id)
                .map(|info| format!(" (pid {})", info.pid))
                .unwrap_or_default();
            return Err(format!(
                "capy's background process for thread {}{pid} doesn't answer (see {})",
                target.id.short(),
                home.daemon_log().display()
            ));
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(LAST_RETRY);
    }
}

/// One attempt. None: nobody is listening, or whoever is was about to exit
pub(super) async fn connect(
    home: &Home,
    id: ThreadId,
    hello: &Hello,
) -> Result<Option<Client>, String> {
    // The daemon's own record first: it may have started with another XDG_RUNTIME_DIR
    let socket = match RunInfo::read(home, id) {
        Some(info) => info.socket,
        None => home.socket_path(id).map_err(|e| e.to_string())?,
    };
    let stream = match UnixStream::connect(&socket).await {
        Ok(stream) => stream,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return Err(format!("can't open {}: {e}", socket.display()));
        }
        Err(_) => return Ok(None),
    };
    // What the user types goes to whoever listens here: only to their own processes
    match stream.peer_cred() {
        Ok(peer) if peer.uid() == crate::paths::effective_uid() => {}
        Ok(_) => return Err(format!("{} belongs to another user", socket.display())),
        // Already closed again
        Err(_) => return Ok(None),
    }
    match client::connect(stream, hello.clone(), None).await {
        Ok(client) => Ok(Some(client)),
        Err(ConnectError::Closed) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// A daemon this client started
struct Child {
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
        // The real file, not a link the updater moves: the daemon should be this version
        let exe = std::env::current_exe().map_err(failed)?;
        let exe = exe.canonicalize().unwrap_or(exe);
        let mut command = Command::new(exe);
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
        let mut child = command.spawn().map_err(failed)?;
        let (ended, exit) = mpsc::channel();
        // Reaps the daemon when it exits before this client does, so it leaves no zombie. The daemon closes its
        // stdout when it is ready
        std::thread::spawn(move || {
            let mut problem = String::new();
            if let Some(stdout) = child.stdout.take() {
                let _ = stdout.take(64 * 1024).read_to_string(&mut problem);
            }
            let code = child.wait().ok().and_then(|status| status.code());
            let _ = ended.send(Exit {
                code,
                problem: problem.trim().to_string(),
            });
        });
        Ok(Self {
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
