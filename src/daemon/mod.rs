//! `capy daemon`: the background process that hosts one thread (docs/design/daemon.md, section 1).
//!
//! It takes the thread's lock, opens or prepares the thread, listens on a Unix socket and serves any number of
//! clients (conn.rs). It outlives them: a turn runs to its end with nobody attached, and an idle daemon stays for the
//! linger time so a client that comes back finds it warm. Clients start it on demand (spawn.rs).
//!
//! Order matters at both ends. The lock is taken first and proves this process owns the thread, so whatever socket
//! and run file are there are stale. On exit the socket and run file are removed while the lock is still held, so a
//! successor's files are never touched.
//!
//! A daemon doesn't stay on the version it was started with: when its thread is idle it becomes the version its client
//! has, in the same process (upgrade.rs).
//!
//! The TUI uses one unless it is told not to ([`wanted`]) or can't start one. Unix only, like the socket.

pub mod conn;
mod files;
pub mod host;
mod log;
pub mod spawn;
pub mod stop;
mod token;
pub mod upgrade;

use std::io::Write;
use std::os::unix::net::UnixListener as StdListener;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::paths::Home;
use crate::prompt::SessionPrompt;
use crate::session::{self, End, Handle, Session, State, Status};
use crate::skills::SkillCatalog;
use crate::thread::{self, ThreadId, ThreadLock, ThreadStore};
use crate::update;
use files::RunFiles;
pub use files::{RunInfo, with_run_file};
use upgrade::{Inherited, Resumed, Stayed, Upgrader};

/// Exit code of a daemon that found its thread taken: the other owner serves the clients (EX_TEMPFAIL)
const EXIT_TAKEN: u8 = 75;
/// How long connections get to pass on their last events when the daemon exits
const FLUSH: Duration = Duration::from_secs(1);
/// How long a thread that isn't saved outlives its last client: one whose connection broke comes back at once
const RETURN: Duration = Duration::from_secs(2);

/// A version that took over and got this far without a client counts as one that starts
const SETTLED_AFTER: Duration = Duration::from_secs(5);

/// Whether threads run in background processes: `[daemon] enabled` in the config, unless `CAPY_NO_DAEMON=1`
pub fn wanted(registry: &crate::llm::Registry) -> bool {
    !is_set("CAPY_NO_DAEMON") && registry.daemon().enabled
}

/// `CAPY_DAEMON=1`: `capy -p` too runs its task in a background process and waits for it there. For tests
pub fn wanted_for_print() -> bool {
    is_set("CAPY_DAEMON")
}

fn is_set(variable: &str) -> bool {
    std::env::var_os(variable).is_some_and(|value| !value.is_empty() && value != "0")
}

/// What the spawner passes. The working directory and environment are the thread's
#[derive(clap::Args, Debug, Clone, PartialEq, Eq)]
pub struct DaemonArgs {
    /// The thread to host (a whole id)
    #[arg(long, value_name = "ID", required_unless_present = "preflight")]
    pub thread: Option<ThreadId>,
    /// The thread doesn't exist yet; without this it must
    #[arg(long)]
    pub new: bool,
    /// Don't linger: exit as soon as no turn runs and no client is attached (`capy -p`)
    #[arg(long)]
    pub exit_when_done: bool,
    // From here on: how one version of capy starts another. Every version has to understand these (upgrade.rs)
    /// Say what this executable is and can read, and exit
    #[arg(long, exclusive = true)]
    pub preflight: bool,
    /// Go on as the daemon this process was until now, with what it left open
    #[arg(long, requires_all = ["listener_fd", "lock_fd"], conflicts_with_all = ["new", "exit_when_done"])]
    pub adopt: bool,
    /// The listening socket
    #[arg(long, value_name = "FD", requires = "adopt")]
    pub listener_fd: Option<i32>,
    /// The thread's lock file
    #[arg(long, value_name = "FD", requires = "adopt")]
    pub lock_fd: Option<i32>,
    /// What else the previous version had to say
    #[arg(long, value_name = "FD", requires = "adopt")]
    pub handover_fd: Option<i32>,
}

/// The waiting times. The variables are for tests
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Times {
    /// Idle with nobody attached
    linger: Duration,
    /// Until the client that started the daemon must have connected
    first_client: Duration,
    /// An approval with nobody attached who could answer it
    approval: Duration,
    /// A client that doesn't take a write
    write: Duration,
    /// The next version's answer to `--preflight`
    preflight: Duration,
    /// How often an idle daemon looks whether there is a newer version
    recheck: Duration,
}

impl Times {
    fn from_env(exit_when_done: bool) -> Self {
        let ms = |name: &str, default: Duration| {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse().ok())
                .map_or(default, Duration::from_millis)
        };
        let mut times = Self {
            linger: ms("CAPY_DAEMON_LINGER_MS", Duration::from_secs(10 * 60)),
            first_client: ms("CAPY_DAEMON_FIRST_CLIENT_MS", Duration::from_secs(30)),
            approval: ms("CAPY_DAEMON_APPROVAL_MS", Duration::from_secs(24 * 60 * 60)),
            write: ms("CAPY_DAEMON_WRITE_MS", Duration::from_secs(5)),
            preflight: ms("CAPY_DAEMON_PREFLIGHT_MS", Duration::from_secs(3)),
            recheck: ms("CAPY_DAEMON_RECHECK_MS", Duration::from_secs(5 * 60)),
        };
        if exit_when_done {
            times.linger = Duration::ZERO;
        }
        times
    }
}

/// Run the daemon. Until it is ready, a problem is written to stdout for the client that started it
pub fn run(args: &DaemonArgs) -> ExitCode {
    if args.preflight {
        return match upgrade::print_preflight() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }
    // Its own session, so closing the terminal or Ctrl+C in it doesn't reach the daemon. This fails, harmlessly,
    // when a shell started it by hand as a group leader
    let _ = rustix::process::setsid();
    let ready = match prepare(args) {
        Ok(Some(ready)) => ready,
        Ok(None) => {
            tracing::info!("the thread already has an owner");
            return ExitCode::from(EXIT_TAKEN);
        }
        Err(problem) => {
            tracing::error!("couldn't start: {problem}");
            let _ = writeln!(std::io::stdout(), "{problem}");
            return ExitCode::FAILURE;
        }
    };
    // Ready: let go of the client's pipe
    if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
        let _ = rustix::stdio::dup2_stdout(null);
    }
    ready.serve()
}

/// A daemon that owns its thread and listens, but doesn't answer yet
struct Ready {
    config: session::Config,
    home: Home,
    lock: Arc<ThreadLock>,
    door: Door,
    files: RunFiles,
    times: Times,
    /// Switch to a newer version without being told
    follow: bool,
    resumed: Resumed,
}

/// Where clients come in
struct Door {
    listener: StdListener,
    /// What they have to show
    token: Option<String>,
}

/// Everything that can fail before the daemon is up. None: another process has the thread
fn prepare(args: &DaemonArgs) -> Result<Option<Ready>, String> {
    // Before anything else opens a file
    let inherited = args.adopt.then(|| Inherited::take(args));
    let id = args.thread.ok_or("no thread to host")?;
    let home = Home::from_env().ok_or("neither CAPY_HOME nor HOME is set")?;
    if let Err(e) = log::init(&home, id) {
        // stderr is the log too, when a client started this
        eprintln!("capy daemon: couldn't open the log: {e}");
    }
    let registry = &*crate::llm::REGISTRY;
    let store = ThreadStore::new(home.clone()).with_persist(registry.threads().persist);
    let mut listener = None;
    let mut resumed = Resumed::default();
    let lock = match inherited.transpose()?.map(Inherited::into_parts) {
        None => store.lock(id),
        Some((socket, lock, handover)) => {
            listener = Some(socket);
            resumed = Inherited::read(handover, id);
            store.adopt_lock(id, lock)
        }
    };
    let lock = match lock {
        Ok(lock) => Arc::new(lock),
        Err(thread::Error::Locked(_)) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let files = if resumed.adopted {
        RunFiles::adopt(&home, id)
    } else {
        // With the lock held, leftovers of this thread are from a dead daemon. A client that lost the race for the
        // lock sees the new run file and waits for the socket
        RunFiles::claim(&home, id)
    };
    let files = files.map_err(|e| e.to_string())?;
    // This daemon is here because the one before died in the middle of becoming another version
    if let Some(version) = files.died_switching() {
        tracing::error!("capy {version} died while it took over this thread");
        update::start_failed(home.root(), version);
    }
    files::sweep(&home, &store);

    let mut warnings: Vec<String> = registry.warning.clone().into_iter().collect();
    // An adopted thread without a message isn't on disk yet either
    let config = if (args.new || resumed.adopted) && !store.exists(id) {
        let prompt = SessionPrompt::capture()
            .map_err(|e| format!("can't read the working directory: {e}"))?;
        let external = crate::skills::external_skills_enabled(
            registry.external_skills(),
            std::env::var_os("CAPY_DISABLE_EXTERNAL_SKILLS").as_deref(),
        );
        let user_home = std::env::var_os("HOME").map(PathBuf::from);
        let skills = SkillCatalog::discover(
            prompt.workspace_root(),
            prompt.git_root(),
            Some(&home),
            user_home.as_deref(),
            external,
        );
        warnings.extend(skills.warning().map(str::to_string));
        let mut config = session::Config::new(registry, prompt, skills);
        config.lock = Some(lock.clone());
        config
    } else {
        let resume = session::open_locked(&store, lock.clone()).map_err(|e| e.to_string())?;
        // The thread brings its own frozen prompt and skills
        let prompt = resume.prompt().clone();
        let mut config = session::Config::new(registry, prompt, SkillCatalog::default());
        config.resume = Some(resume);
        config
    };
    let config = session::Config {
        store: Some(store),
        warnings,
        carry: resumed.carry.take(),
        ..config
    }
    .sandboxed();
    let token = token::required(&home).map_err(|e| e.to_string())?;
    let listener = match listener {
        Some(listener) => listener,
        None => files
            .listen()
            .map_err(|e| format!("couldn't listen on {}: {e}", files.socket().display()))?,
    };
    Ok(Some(Ready {
        config,
        home,
        lock,
        door: Door { listener, token },
        files,
        times: Times::from_env(args.exit_when_done),
        // One started for a single `capy -p` is gone before it matters
        follow: !args.exit_when_done && registry.daemon().follow_updates,
        resumed,
    }))
}

impl Ready {
    fn serve(self) -> ExitCode {
        let runtime = match tokio::runtime::Runtime::new() {
            Ok(runtime) => runtime,
            Err(e) => {
                tracing::error!("couldn't start the async runtime: {e}");
                self.files.remove();
                return ExitCode::FAILURE;
            }
        };
        let Self {
            mut config,
            home,
            lock,
            door,
            mut files,
            times,
            follow,
            mut resumed,
        } = self;
        let mcp = crate::mcp::start(runtime.handle());
        config.warnings.extend(mcp.warning);
        config.notices = Some(session::Notices::start(mcp.notices));
        let session = Session::spawn(config, runtime.handle());
        let code = runtime.block_on(async {
            let mut connections = JoinSet::new();
            let upgrader = Upgrader::new(home, lock.clone(), follow, resumed.floor.take(), &times);
            let end = supervise(
                door,
                &session,
                &mut files,
                times,
                &mut connections,
                upgrader,
                &resumed,
            )
            .await;
            // The session is over and its journal synced. The files go while the thread is still ours, then the
            // thread is free for another process, whatever stopping the MCP servers takes
            files.remove();
            drop(lock);
            let _ = tokio::time::timeout(FLUSH, async {
                while connections.join_next().await.is_some() {}
            })
            .await;
            crate::mcp::shutdown().await;
            match end {
                Ok(why) => {
                    tracing::info!("exiting: {why}");
                    ExitCode::SUCCESS
                }
                Err(problem) => {
                    tracing::error!("exiting: {problem}");
                    ExitCode::FAILURE
                }
            }
        });
        // A blocking tool call may still sit in a runtime thread; don't wait for it
        runtime.shutdown_background();
        code
    }
}

/// Accept clients and keep the run file up to date until there is a reason to stop. The session has ended when this
/// returns
async fn supervise(
    Door { listener, token }: Door,
    session: &Handle,
    files: &mut RunFiles,
    times: Times,
    connections: &mut JoinSet<()>,
    mut upgrader: Upgrader,
    resumed: &Resumed,
) -> Result<&'static str, String> {
    let setup = async || -> std::io::Result<_> {
        listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(listener)?;
        // Caught and dropped: the default would end the process. Not SIG_IGN, which bash children would inherit
        let _ = signal(SignalKind::hangup())?;
        let _ = signal(SignalKind::interrupt())?;
        Ok((listener, signal(SignalKind::terminate())?))
    };
    let (listener, mut terminate) = match setup().await {
        Ok(ready) => ready,
        Err(e) => {
            session.close(End::Interrupted).await;
            return Err(format!("couldn't start serving: {e}"));
        }
    };
    // From here on this version counts as started
    let mut settled = files.is_switching().then(|| Instant::now() + SETTLED_AFTER);
    let mut changes = session.status();
    // After a switch the clients come back. Without a saved thread it's as if none had come yet: wait for them
    let mut seen_client = resumed.adopted && changes.borrow().saved;
    // What the current status is heading for, and since when
    let mut pending: Option<(Due, u64, Instant)> = resumed
        .lingering_since(times.linger)
        .map(|since| (Due::Leave(Leave::Lingered), 0, since));
    tracing::info!("listening on {}", files.socket().display());
    loop {
        let status = changes.borrow_and_update().clone();
        if status.ended {
            return Ok("asked to shut down");
        }
        seen_client |= status.clients > 0;
        files.set_state(status.state, status.tasks).await;
        if settled.is_some_and(|at| status.clients > 0 || Instant::now() >= at) {
            settled = None;
            files.set_switching(None).await;
        }
        let next = due(&status, seen_client);
        if next != pending.map(|(due, activity, _)| (due, activity)) {
            pending = next.map(|(due, activity)| (due, activity, Instant::now()));
        }
        let timer = async {
            match pending {
                Some((due, _, since)) => {
                    tokio::time::sleep_until(since + due.wait(&times)).await;
                    due
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            changed = changes.changed() => if changed.is_err() && !changes.borrow().ended {
                return Err("the session crashed".to_string());
            },
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => if is_ours(&stream) {
                    let upgrades = Some(upgrader.upgrades().clone());
                    let options = conn::Options::socket(times.write, upgrades, token.clone());
                    connections.spawn(conn::serve(stream, session.clone(), options));
                },
                Err(e) => {
                    // Out of file descriptors, most likely: don't spin
                    tracing::error!("couldn't accept a client: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            _ = terminate.recv() => {
                session.close(End::Interrupted).await;
                return Ok("SIGTERM");
            }
            // The loop does the rest
            () = async {
                match settled {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {}
            image = upgrader.due(&status, seen_client, session) => {
                let linger_until = match pending {
                    Some((due @ Due::Leave(Leave::Lingered), _, since)) => Some(since + due.wait(&times)),
                    _ => None,
                };
                files.set_switching(Some(image.version())).await;
                let stayed = tokio::select! {
                    biased;
                    // Not lost in the switch: the next version wouldn't know of it
                    _ = terminate.recv() => {
                        session.close(End::Interrupted).await;
                        return Ok("SIGTERM");
                    }
                    stayed = upgrader.switch(&image, &listener, session, connections, linger_until) => stayed,
                };
                files.set_switching(None).await;
                if stayed == Stayed::Disconnected {
                    seen_client = status.saved;
                }
            }
            due = timer => {
                pending = None;
                match due {
                    Due::ExpireApproval(id) => session.expire_approval(id, times.approval),
                    // Someone may have come in the meantime: then the status changed and the loop goes on
                    Due::Leave(why) => if session.close_if_unattended().await {
                        return Ok(why.text());
                    },
                }
            }
        }
    }
}

/// Something that happens when a status lasts long enough
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Due {
    Leave(Leave),
    /// Deny this approval: nobody can answer it
    ExpireApproval(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leave {
    NoClientCame,
    /// Nothing would be left to come back to
    NothingToKeep,
    /// The user has read that a key is missing, sets one and opens the thread again: that needs a new process
    NoKey,
    Lingered,
}

impl Leave {
    fn text(self) -> &'static str {
        match self {
            Leave::NoClientCame => "no client came",
            Leave::NothingToKeep => "the last client left and there is no saved thread",
            Leave::NoKey => "idle with no client and no key for its model",
            Leave::Lingered => "idle with no client",
        }
    }
}

impl Due {
    fn wait(self, times: &Times) -> Duration {
        match self {
            Due::Leave(Leave::NoClientCame) => times.first_client,
            Due::Leave(Leave::NothingToKeep | Leave::NoKey) => times.linger.min(RETURN),
            Due::Leave(Leave::Lingered) => times.linger,
            Due::ExpireApproval(_) => times.approval,
        }
    }
}

/// The lifetime policy (section 1.4). The number restarts the wait when it changes: someone came and left, or a turn
/// ran, since the wait began
fn due(status: &Status, seen_client: bool) -> Option<(Due, u64)> {
    match (status.state, status.approval) {
        // Background tasks keep their process, as long as somebody can come back to them
        (State::Idle, _) if status.clients == 0 && !(status.saved && status.tasks > 0) => {
            let leave = match (seen_client, status.saved) {
                (false, _) => Leave::NoClientCame,
                (true, false) => Leave::NothingToKeep,
                (true, true) if status.no_key => Leave::NoKey,
                (true, true) => Leave::Lingered,
            };
            Some((Due::Leave(leave), status.activity))
        }
        // Clients that can't approve come and go without restarting this one
        (State::Approval, Some(id)) if status.approvers == 0 => Some((Due::ExpireApproval(id), 0)),
        _ => None,
    }
}

/// Only this user's processes may talk to the daemon (section 9). The socket's mode already says so; this also
/// covers a socket whose directory was opened up
fn is_ours(stream: &UnixStream) -> bool {
    let peer = stream.peer_cred().map(|peer| peer.uid());
    let ours = allowed(peer.as_ref().ok().copied(), crate::paths::effective_uid());
    if !ours {
        tracing::warn!("refused a connection from {peer:?}");
    }
    ours
}

fn allowed(peer: Option<u32>, own: u32) -> bool {
    peer == Some(own)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> Status {
        Status {
            state: State::Idle,
            clients: 0,
            approvers: 0,
            approval: None,
            saved: true,
            tasks: 0,
            no_key: false,
            activity: 4,
            ended: false,
        }
    }

    #[test]
    fn an_idle_daemon_leaves_when_nobody_is_there() {
        let leave = |status: &Status, seen| due(status, seen).map(|(due, _)| due);
        assert_eq!(
            leave(&status(), false),
            Some(Due::Leave(Leave::NoClientCame))
        );
        assert_eq!(leave(&status(), true), Some(Due::Leave(Leave::Lingered)));
        let working = Status {
            tasks: 1,
            ..status()
        };
        assert_eq!(leave(&working, true), None);
        // Nobody typed anything, or the thread isn't kept
        let unsaved = Status {
            saved: false,
            ..status()
        };
        assert_eq!(
            leave(&unsaved, true),
            Some(Due::Leave(Leave::NothingToKeep))
        );
        // Only a new process sees the key that the user sets now
        let no_key = Status {
            no_key: true,
            ..status()
        };
        assert_eq!(leave(&no_key, true), Some(Due::Leave(Leave::NoKey)));
        let attended = Status {
            clients: 1,
            ..no_key
        };
        assert_eq!(due(&attended, true), None);
        let running = Status {
            state: State::Running,
            ..status()
        };
        assert_eq!(due(&running, true), None);
        // Someone came and left again: the wait starts over
        let later = Status {
            activity: 6,
            ..status()
        };
        assert_ne!(due(&later, true), due(&status(), true));
    }

    #[test]
    fn an_approval_expires_only_without_someone_to_answer() {
        let asking = Status {
            state: State::Approval,
            approval: Some(3),
            ..status()
        };
        assert_eq!(due(&asking, true), Some((Due::ExpireApproval(3), 0)));
        // A `capy -p` client watching can't answer, and doesn't restart the wait
        let watched = Status {
            clients: 1,
            activity: 9,
            ..asking.clone()
        };
        assert_eq!(due(&watched, true), due(&asking, true));
        let attended = Status {
            clients: 1,
            approvers: 1,
            ..asking
        };
        assert_eq!(due(&attended, true), None);
    }

    #[test]
    fn the_defaults_are_the_owners_decisions() {
        let times = Times::from_env(false);
        assert_eq!(times.linger, Duration::from_secs(600));
        assert_eq!(times.approval, Duration::from_secs(86_400));
        assert_eq!(Times::from_env(true).linger, Duration::ZERO);
    }

    #[test]
    fn only_the_same_user_is_let_in() {
        assert!(allowed(Some(501), 501));
        assert!(!allowed(Some(502), 501));
        assert!(!allowed(Some(0), 501));
        // Unknown is not allowed either
        assert!(!allowed(None, 501));
    }
}
