//! A daemon that becomes another version of capy while its thread is idle (docs/design/daemon.md, sections 5.3 to 5.6).
//!
//! The process stays: `exec` replaces the program, and the listening socket and the thread's lock go along as open
//! descriptors. So the pid, the socket and the lock never change, and a client that connects meanwhile waits in the
//! socket's queue instead of being refused. A turn is never touched: nothing happens before it is over.
//!
//! - What to switch to (5.4): the version of the newest attached client; without clients, `~/.capy/current`; before
//!   either, what `daemon.upgrade` asked for. Connections report clients and requests through [`Upgrades`].
//! - When: [`Upgrader::due`] resolves once the thread is idle, no MCP server is still connecting and the new
//!   executable has passed its [`preflight`].
//! - How (5.5): [`Upgrader::switch`] freezes the session (which syncs the journal and sends the clients away), stops
//!   the MCP servers, writes the handover file and calls `exec`. Until `exec` succeeds everything can be undone.
//! - The other side: [`Inherited`] takes the descriptors, and `prepare` in mod.rs goes on from there.
//!
//! Three things are read by other versions of capy: the flags of `capy daemon --adopt`, what `--preflight` prints and
//! the handover file. They may only gain optional parts. An incompatible change needs a new number in [`HANDOVER`].

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixListener as StdListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rustix::io::FdFlags;
use semver::Version;
use serde::{Deserialize, Serialize};
use tokio::net::UnixListener;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use super::files::RunInfo;
use super::{DaemonArgs, Times, spawn};
use crate::client::Client;
use crate::paths::Home;
use crate::proto::{ClientInfo, Hello, PROTOCOL, Range, VERSION};
use crate::session::{
    Announce, Carry, Command, CommandError, CommandResult, ErrorCode, Freeze, Handle, Level,
    Response, State, Status,
};
use crate::thread::journal::FORMAT as JOURNAL;
use crate::thread::{ThreadId, ThreadLock, ThreadStore, now_ms};
use crate::update;

/// Announced in `welcome`: `daemon.upgrade` works here
pub const CAPABILITY: &str = "upgrade.exec";
/// The formats of the handover (flags and file) this version can read. It writes the last one
const HANDOVER: &[u32] = &[1];
/// The clients' last lines have this long to go out
const FLUSH: Duration = Duration::from_millis(200);
/// An MCP server that is still connecting holds the upgrade up this long; then it is started anew
const SETTLE: Duration = Duration::from_secs(30);
/// More than any handover file
const MAX_HANDOVER: u64 = 1024 * 1024;

fn own_version() -> Version {
    update::running_version()
}

// ---------------------------------------------------------------------------------------------------------------
// What to switch to

/// Where connections report who is there and what was asked for
#[derive(Clone)]
pub struct Upgrades(Arc<Shared>);

struct Shared {
    rule: Rule,
    wishes: watch::Sender<Wishes>,
    next_id: AtomicU64,
}

/// Which versions the daemon follows without being told
#[derive(Debug, Clone)]
struct Rule {
    home: Home,
    own: Version,
    /// Only versions above this one: after a switch on request to an older version, the clients that still run the
    /// newer one don't pull the daemon back
    floor: Version,
    follow: bool,
}

#[derive(Debug, Default)]
struct Wishes {
    clients: Vec<Present>,
    /// The newest client that was turned away because this daemon can't talk to it. It is waiting for the upgrade
    refused: Option<Target>,
    asked: Option<Target>,
}

#[derive(Debug)]
struct Present {
    id: u64,
    /// `capy -p`: its one turn is about to start or just over, and it leaves by itself
    print: bool,
    target: Option<Target>,
}

/// An executable to switch to
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    exe: PathBuf,
    /// What it is said to be. The preflight finds out
    version: Option<Version>,
    asked: bool,
    allow_downgrade: bool,
}

impl Target {
    /// For the user
    fn name(&self) -> String {
        match &self.version {
            Some(version) => version.to_string(),
            None => self.exe.display().to_string(),
        }
    }
}

impl Rule {
    fn follows(&self, version: &Version) -> bool {
        self.follow
            && *version > self.own
            && *version > self.floor
            && !update::is_avoided(self.home.root(), version)
    }

    /// The client's executable, if the daemon should become it
    fn target(&self, client: &ClientInfo) -> Option<Target> {
        let version = Version::parse(&client.version).ok()?;
        if !self.follows(&version) {
            return None;
        }
        // The real file: a client started through `~/.capy/current` names a link that may point elsewhere tomorrow
        let exe = PathBuf::from(client.exe.as_ref()?).canonicalize().ok()?;
        acceptable(&exe).ok()?;
        Some(Target {
            exe,
            version: Some(version),
            asked: false,
            allow_downgrade: false,
        })
    }

    /// What `~/.capy/current` points at, if it is newer
    fn current(&self) -> Option<Target> {
        let (version, exe) = update::current(self.home.root())?;
        self.follows(&version).then_some(Target {
            exe,
            version: Some(version),
            asked: false,
            allow_downgrade: false,
        })
    }

    /// A request goes first, then the newest client, and `current` counts only when nobody is attached: the daemon
    /// shouldn't get ahead of the client the user is looking at. `skip` leaves out what just failed
    fn wanted(
        &self,
        wishes: &Wishes,
        attended: bool,
        skip: impl Fn(&Path) -> bool,
    ) -> Option<Target> {
        if let Some(asked) = &wishes.asked {
            return Some(asked.clone());
        }
        let clients = wishes.clients.iter().filter_map(|c| c.target.clone());
        let current = (!attended && wishes.clients.is_empty())
            .then(|| self.current())
            .flatten();
        clients
            .chain(wishes.refused.clone())
            .chain(current)
            .filter(|target| !skip(&target.exe))
            .max_by(|a, b| a.version.cmp(&b.version))
    }
}

impl Upgrades {
    fn new(rule: Rule) -> Self {
        Self(Arc::new(Shared {
            rule,
            wishes: watch::Sender::new(Wishes::default()),
            next_id: AtomicU64::new(0),
        }))
    }

    /// A client said hello. It counts until the returned guard is dropped
    pub fn arrived(&self, client: &ClientInfo) -> Arrival {
        let id = self.0.next_id.fetch_add(1, Ordering::Relaxed);
        let present = Present {
            id,
            print: client.kind == "print",
            target: self.0.rule.target(client),
        };
        self.0.wishes.send_modify(|w| w.clients.push(present));
        Arrival {
            upgrades: self.clone(),
            id,
        }
    }

    /// A client was turned away: there is no protocol version both know. Says whether the daemon will become the
    /// client's version, so that trying again helps
    pub fn refused(&self, client: &ClientInfo) -> bool {
        let Some(target) = self.0.rule.target(client) else {
            return false;
        };
        self.0.wishes.send_if_modified(|wishes| {
            let newer = wishes
                .refused
                .as_ref()
                .is_none_or(|known| known.version < target.version);
            if newer {
                wishes.refused = Some(target);
            }
            newer
        });
        true
    }

    /// `daemon.upgrade`. What can be checked now is; the rest is up to the preflight
    pub fn request(&self, exe: &str, allow_downgrade: bool) -> CommandResult {
        let invalid = |problem| CommandError::new(ErrorCode::InvalidParams, problem);
        let path = Path::new(exe);
        if !path.is_absolute() {
            return Err(invalid(format!("{exe} is not an absolute path")));
        }
        let path = path
            .canonicalize()
            .map_err(|e| invalid(format!("{exe}: {e}")))?;
        acceptable(&path).map_err(invalid)?;
        tracing::info!("asked to switch to {}", path.display());
        self.0.wishes.send_modify(|wishes| {
            wishes.asked = Some(Target {
                exe: path,
                version: None,
                asked: true,
                allow_downgrade,
            });
        });
        Ok(Response::Scheduled { scheduled: true })
    }

    /// For `daemon.status`, whose asker is a client
    pub fn pending(&self) -> Option<String> {
        let wishes = self.0.wishes.borrow();
        let target = self.0.rule.wanted(&wishes, true, |_| false)?;
        Some(target.name())
    }
}

/// An attached client, as far as upgrades are concerned
pub struct Arrival {
    upgrades: Upgrades,
    id: u64,
}

impl Drop for Arrival {
    fn drop(&mut self) {
        let wishes = &self.upgrades.0.wishes;
        wishes.send_modify(|w| w.clients.retain(|client| client.id != self.id));
    }
}

/// Another process of this user can ask the daemon to run any file, which it could as well run itself. But the file
/// must not be one that someone else can change (section 9)
fn acceptable(exe: &Path) -> Result<(), String> {
    let meta = fs::metadata(exe).map_err(|e| format!("{}: {e}", exe.display()))?;
    let problem = if !meta.is_file() || meta.mode() & 0o111 == 0 {
        "is not an executable file"
    } else if meta.uid() != crate::paths::effective_uid() && meta.uid() != 0 {
        "belongs to another user"
    } else if meta.mode() & 0o002 != 0 {
        "can be changed by any user"
    } else {
        return Ok(());
    };
    Err(format!("{} {problem}", exe.display()))
}

// ---------------------------------------------------------------------------------------------------------------
// The preflight

/// What `capy daemon --preflight` prints
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Preflight {
    version: String,
    protocol: Range,
    /// Formats it can take over from
    handover: Vec<u32>,
    /// Journal formats it can open
    journal: Vec<u32>,
}

impl Preflight {
    fn this() -> Self {
        Self {
            version: VERSION.to_string(),
            protocol: PROTOCOL,
            handover: HANDOVER.to_vec(),
            journal: (1..=JOURNAL).collect(),
        }
    }
}

/// `capy daemon --preflight`: prove that this executable runs here, and say what it can read
pub fn print_preflight() -> io::Result<()> {
    let line = serde_json::to_string(&Preflight::this()).map_err(io::Error::other)?;
    writeln!(io::stdout(), "{line}")
}

/// Run the executable's preflight. The error completes "couldn't switch to capy X: …"
async fn preflight(exe: PathBuf, limit: Duration) -> Result<Preflight, String> {
    acceptable(&exe)?;
    let mut command = tokio::process::Command::new(&exe);
    command
        .args(["daemon", "--preflight"])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    // It starts at once, and the future only waits for it
    let output = crate::start::alone(|| command.output());
    let output = tokio::time::timeout(limit, output)
        .await
        .map_err(|_| format!("it gave no answer within {limit:?}"))?
        .map_err(|e| format!("it doesn't run: {e}"))?;
    if !output.status.success() {
        // An older capy doesn't know --preflight and ends here
        return Err(format!(
            "it can't take over a running thread ({})",
            output.status
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("its preflight answer makes no sense: {e}"))
}

/// An executable that passed
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    target: Target,
    version: Version,
}

impl Image {
    pub fn version(&self) -> &Version {
        &self.version
    }
}

/// Whether the target may take over, now that it said what it is
fn judge(rule: &Rule, target: &Target, answer: &Preflight) -> Result<Version, String> {
    let version = Version::parse(&answer.version)
        .map_err(|e| format!("its version `{}` is none: {e}", answer.version))?;
    if target.asked {
        if version < rule.own && !target.allow_downgrade {
            return Err(format!("{version} is older than {}", rule.own));
        }
    } else if !rule.follows(&version) {
        return Err(format!("it turned out to be {version}"));
    }
    if !HANDOVER.last().is_some_and(|h| answer.handover.contains(h)) {
        return Err("it can't read this version's handover".to_string());
    }
    if !answer.journal.contains(&JOURNAL) {
        return Err("it can't read this version's journals".to_string());
    }
    Ok(version)
}

// ---------------------------------------------------------------------------------------------------------------
// When, and the switch

/// The daemon's side: decides when to switch, and does it
pub struct Upgrader {
    upgrades: Upgrades,
    wishes: watch::Receiver<Wishes>,
    lock: Arc<ThreadLock>,
    preflight_limit: Duration,
    recheck: Duration,
    /// The last preflight. It goes on while the daemon does something else, so a thread that is idle only for moments
    /// gets there too
    check: Option<Check>,
    /// What didn't work, and when. It gets another chance after the recheck time, but the user hears of it once
    failed: HashMap<PathBuf, Instant>,
    /// Since when only a connecting MCP server is in the way
    settling: Option<Instant>,
}

struct Check {
    exe: PathBuf,
    since: Instant,
    answer: JoinHandle<Result<Preflight, String>>,
}

impl Drop for Check {
    fn drop(&mut self) {
        self.answer.abort();
    }
}

/// Why this image is still running after [`Upgrader::switch`]
#[derive(Debug, PartialEq, Eq)]
pub enum Stayed {
    /// Nothing changed, the clients are still there
    Untouched,
    /// The clients were sent away and will be back
    Disconnected,
}

impl Upgrader {
    /// `follow`: switch without being told, too
    pub(super) fn new(
        home: Home,
        lock: Arc<ThreadLock>,
        follow: bool,
        floor: Option<Version>,
        times: &Times,
    ) -> Self {
        let own = own_version();
        let upgrades = Upgrades::new(Rule {
            home,
            floor: floor.unwrap_or_else(|| own.clone()),
            own,
            follow,
        });
        Self {
            wishes: upgrades.0.wishes.subscribe(),
            upgrades,
            lock,
            preflight_limit: times.preflight,
            recheck: times.recheck,
            check: None,
            failed: HashMap::new(),
            settling: None,
        }
    }

    pub fn upgrades(&self) -> &Upgrades {
        &self.upgrades
    }

    fn rule(&self) -> &Rule {
        &self.upgrades.0.rule
    }

    /// Wait until this daemon should be replaced: there is something to switch to and, as far as `status` tells, the
    /// thread is idle. Can be dropped and called again with a new status at any time
    pub async fn due(&mut self, status: &Status, seen_client: bool, session: &Handle) -> Image {
        loop {
            let Some(target) = self.wanted(status, seen_client) else {
                self.settling = None;
                let recheck = self.recheck;
                tokio::select! {
                    // Never closed: `upgrades` holds the sender
                    _ = self.wishes.changed() => {}
                    // `current` may have moved
                    _ = tokio::time::sleep(recheck) => {}
                }
                continue;
            };
            if !crate::mcp::connecting() {
                self.settling = None;
            } else if self.settling.get_or_insert_with(Instant::now).elapsed() < SETTLE {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            let answer = self.check(&target).await;
            match answer.and_then(|answer| judge(self.rule(), &target, &answer)) {
                Ok(version) => return Image { target, version },
                Err(problem) => {
                    if let Some(announce) = self.failed(&target, &problem) {
                        session.notify(announce.level, announce.text);
                    }
                }
            }
        }
    }

    fn wanted(&mut self, status: &Status, seen_client: bool) -> Option<Target> {
        let wishes = self.wishes.borrow_and_update();
        let idle = status.state == State::Idle
            && !status.ended
            && status.tasks == 0
            // Otherwise the daemon is about to leave
            && (status.clients > 0 || status.saved)
            && !wishes.clients.iter().any(|client| client.print);
        if !idle {
            return None;
        }
        // The client that started this daemon hasn't come yet: don't run away from it
        let attended = status.clients > 0 || !seen_client;
        let failed = |exe: &Path| {
            self.failed
                .get(exe)
                .is_some_and(|since| since.elapsed() < self.recheck)
        };
        self.upgrades.0.rule.wanted(&wishes, attended, failed)
    }

    /// The target's preflight answer. The preflight survives this call being dropped
    async fn check(&mut self, target: &Target) -> Result<Preflight, String> {
        let limit = self.preflight_limit;
        let usable = |check: &Check| {
            check.exe == target.exe && check.since.elapsed() < limit + Duration::from_secs(5)
        };
        let check = match self.check.take().filter(usable) {
            Some(check) => check,
            None => Check {
                exe: target.exe.clone(),
                since: Instant::now(),
                answer: tokio::spawn(preflight(target.exe.clone(), limit)),
            },
        };
        let answer = (&mut self.check.insert(check).answer).await;
        self.check = None;
        answer.unwrap_or_else(|e| Err(format!("the preflight crashed: {e}")))
    }

    /// Give up on a target for now. What to tell the user, unless they know already
    fn failed(&mut self, target: &Target, problem: &str) -> Option<Announce> {
        tracing::warn!(
            "couldn't switch to capy {} ({}): {problem}",
            target.name(),
            target.exe.display()
        );
        let known = self
            .failed
            .insert(target.exe.clone(), Instant::now())
            .is_some();
        if target.asked {
            self.upgrades.0.wishes.send_modify(|wishes| {
                // Unless something else was asked for since
                wishes.asked.take_if(|asked| asked == target);
            });
        }
        (target.asked || !known).then(|| Announce {
            clients: 0,
            level: Level::Warn,
            text: format!(
                "The background process stays on capy {}. Couldn't switch it to {}: {problem}",
                self.rule().own,
                target.name()
            ),
        })
    }

    /// Become `image`. Only returns if that didn't happen; then everything is as before, except that clients may
    /// have to connect again
    pub async fn switch(
        &mut self,
        image: &Image,
        listener: &UnixListener,
        session: &Handle,
        connections: &mut JoinSet<()>,
        linger_until: Option<Instant>,
    ) -> Stayed {
        let refuse = |this: &mut Self, problem: &str| {
            if let Some(announce) = this.failed(&image.target, problem) {
                session.notify(announce.level, announce.text);
            }
            Stayed::Untouched
        };
        let (carry, clients) = match session.freeze().await {
            Freeze::Frozen { carry, clients } => (carry, clients),
            // Its status changes, and this comes around again after the turn
            Freeze::Busy => return Stayed::Untouched,
            Freeze::InMemory => {
                return refuse(self, "this conversation isn't saved and would be lost");
            }
            Freeze::Failed(problem) => return refuse(self, &problem),
        };
        tracing::info!(
            "switching from capy {} to {} ({})",
            self.rule().own,
            image.version,
            image.target.exe.display()
        );
        let _ = tokio::time::timeout(FLUSH, async {
            while connections.join_next().await.is_some() {}
        })
        .await;
        connections.shutdown().await;
        crate::mcp::shutdown().await;

        let handover = Handover {
            format: HANDOVER[HANDOVER.len() - 1],
            thread: self.lock.id(),
            from_version: VERSION.to_string(),
            floor: Some(
                self.rule()
                    .own
                    .clone()
                    .max(image.version.clone())
                    .to_string(),
            ),
            clients,
            linger_deadline_ms: linger_until.map(|until| {
                now_ms() + until.saturating_duration_since(Instant::now()).as_millis() as u64
            }),
            carry,
        };
        let error = match self.exec(image, listener, &handover) {
            Ok(never) => match never {},
            Err(e) => format!("it couldn't be started: {e}"),
        };

        // Still here. The clients are on their way back and hear about it then
        crate::mcp::restart(&tokio::runtime::Handle::current());
        let announce = self.failed(&image.target, &error);
        session.thaw(announce.map(|announce| Announce {
            clients,
            ..announce
        }));
        Stayed::Disconnected
    }

    fn exec(
        &self,
        image: &Image,
        listener: &UnixListener,
        handover: &Handover,
    ) -> io::Result<std::convert::Infallible> {
        let file = handover.write(&self.rule().home)?;
        let fds = [listener.as_fd(), self.lock.as_fd(), file.as_fd()];
        let mut args: Vec<OsString> = vec![image.target.exe.clone().into()];
        args.extend(["daemon", "--thread"].map(OsString::from));
        args.push(self.lock.id().to_string().into());
        args.push("--adopt".into());
        for (flag, fd) in ["--listener-fd", "--lock-fd", "--handover-fd"]
            .into_iter()
            .zip(fds)
        {
            use std::os::fd::AsRawFd;
            args.push(flag.into());
            args.push(fd.as_raw_fd().to_string().into());
        }
        let args = crate::exec::arguments(args)?;
        // The next image looks for itself. Before `alone`, in the order in which a git starts
        let _stopped = crate::undo::git::stop_all();
        // A program that starts meanwhile would get them too
        crate::start::alone(|| {
            let result = inheritable(&fds, true).and_then(|()| crate::exec::execv(&args));
            inheritable(&fds, false)?;
            result
        })
    }
}

/// Let the next program have these descriptors, or not
fn inheritable(fds: &[BorrowedFd<'_>], yes: bool) -> io::Result<()> {
    let flags = if yes {
        FdFlags::empty()
    } else {
        FdFlags::CLOEXEC
    };
    for fd in fds {
        rustix::io::fcntl_setfd(fd, flags)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// The handover

/// What goes from one image to the next besides the descriptors. No secrets: the environment stays with the process,
/// and everything else is in the journal and config.toml
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Handover {
    format: u32,
    thread: ThreadId,
    from_version: String,
    /// Follow only versions above this one (see [`Rule::floor`])
    #[serde(default)]
    floor: Option<String>,
    /// Clients with a screen that were attached and will be back
    #[serde(default)]
    clients: usize,
    /// When an idle daemon with no client leaves
    #[serde(default)]
    linger_deadline_ms: Option<u64>,
    #[serde(flatten)]
    carry: Carry,
}

impl Handover {
    /// Into a file that has no name any more, so nothing is left behind whatever happens
    fn write(&self, home: &Home) -> io::Result<File> {
        let path = home
            .run_dir()
            .join(format!(".handover-{}-{}", self.thread, std::process::id()));
        // Only a process that died right here can have left one: the pid is ours
        let _ = fs::remove_file(&path);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        fs::remove_file(&path)?;
        file.write_all(&serde_json::to_vec(self).map_err(io::Error::other)?)?;
        file.rewind()?;
        Ok(file)
    }

    fn read(file: File, thread: ThreadId) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Format {
            format: u32,
        }
        let mut bytes = Vec::new();
        file.take(MAX_HANDOVER)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        // The number first: with another one, nothing else has to make sense
        let parse = |e: serde_json::Error| e.to_string();
        let Format { format } = serde_json::from_slice(&bytes).map_err(parse)?;
        if !HANDOVER.contains(&format) {
            return Err(format!("unknown format {format}"));
        }
        let handover: Self = serde_json::from_slice(&bytes).map_err(parse)?;
        if handover.thread != thread {
            return Err(format!("it is for thread {}", handover.thread));
        }
        Ok(handover)
    }
}

/// What the previous image left in this process
pub struct Inherited {
    pub listener: StdListener,
    pub lock: File,
    handover: Option<File>,
}

/// How the daemon goes on after a switch. The default: it doesn't, it was started
#[derive(Debug, Default)]
pub struct Resumed {
    pub adopted: bool,
    pub floor: Option<Version>,
    pub carry: Option<Carry>,
    linger_deadline_ms: Option<u64>,
}

impl Inherited {
    /// Take the descriptors named on the command line. From here on no child inherits them
    pub fn take(args: &DaemonArgs) -> Result<Self, String> {
        let (Some(listener), Some(lock)) = (args.listener_fd, args.lock_fd) else {
            return Err("--adopt needs --listener-fd and --lock-fd".to_string());
        };
        if listener == lock
            || args
                .handover_fd
                .is_some_and(|fd| fd == listener || fd == lock)
        {
            return Err("the inherited descriptors must differ".to_string());
        }
        let listener = StdListener::from(inherit(listener, "--listener-fd")?);
        listener
            .local_addr()
            .map_err(|e| format!("--listener-fd is not a Unix socket: {e}"))?;
        let lock = File::from(inherit(lock, "--lock-fd")?);
        // Doing without it is better than not starting
        let handover = args
            .handover_fd
            .and_then(|fd| inherit(fd, "--handover-fd").ok())
            .map(File::from);
        // The servers the previous image had to kill are still this process's children, and nobody else waits for
        // them. Nothing was started yet, so there are no others
        while let Ok(Some(_)) = rustix::process::wait(rustix::process::WaitOptions::NOHANG) {}
        Ok(Self {
            listener,
            lock,
            handover,
        })
    }

    /// Read the handover. A daemon that can't goes on without: everything that matters is in the journal
    pub fn read(handover: Option<File>, thread: ThreadId) -> Resumed {
        let read = handover
            .ok_or_else(|| "it isn't there".to_string())
            .and_then(|file| Handover::read(file, thread));
        let handover = match read {
            Ok(handover) => handover,
            Err(problem) => {
                tracing::warn!(
                    "now capy {VERSION}, starting cold: couldn't read the handover: {problem}"
                );
                return Resumed {
                    adopted: true,
                    ..Resumed::default()
                };
            }
        };
        tracing::info!("now capy {VERSION}, was {}", handover.from_version);
        let back = Version::parse(&handover.from_version).is_ok_and(|from| from > own_version());
        let text = if back {
            format!("Background process switched back to {VERSION}")
        } else {
            format!("Background process updated to {VERSION}")
        };
        Resumed {
            adopted: true,
            floor: handover.floor.and_then(|floor| Version::parse(&floor).ok()),
            linger_deadline_ms: handover.linger_deadline_ms,
            carry: Some(Carry {
                announce: (handover.clients > 0).then_some(Announce {
                    clients: handover.clients,
                    level: Level::Info,
                    text,
                }),
                ..handover.carry
            }),
        }
    }

    pub fn into_parts(self) -> (StdListener, File, Option<File>) {
        (self.listener, self.lock, self.handover)
    }
}

impl Resumed {
    /// Since when the daemon has been idle without a client, if it was already
    pub fn lingering_since(&self, linger: Duration) -> Option<Instant> {
        let left = Duration::from_millis(self.linger_deadline_ms?.saturating_sub(now_ms()));
        Instant::now().checked_sub(linger.saturating_sub(left))
    }
}

/// Own a descriptor that was left open for this program
fn inherit(fd: RawFd, flag: &str) -> Result<OwnedFd, String> {
    if fd <= 2 {
        return Err(format!("{flag} {fd}: that is a standard stream"));
    }
    // SAFETY: the borrow ends with this call, which reports a number that isn't an open descriptor
    let open = rustix::io::fcntl_getfd(unsafe { BorrowedFd::borrow_raw(fd) });
    open.map_err(|e| format!("{flag} {fd}: {e}"))?;
    // SAFETY: it is open (just checked) and nobody else in this process owns it: the previous image left it open for
    // this purpose, this runs before anything here opens a descriptor to keep, and each is taken once
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    inheritable(&[fd.as_fd()], false).map_err(|e| format!("{flag}: {e}"))?;
    Ok(fd)
}

// ---------------------------------------------------------------------------------------------------------------
// `capy update --rollback`

/// Ask every live daemon that runs `from` to switch to `exe`, also if that is older. They do it when idle. What
/// became of each
pub async fn ask_all(
    home: &Home,
    from: &Version,
    exe: &Path,
) -> Vec<(ThreadId, Result<(), String>)> {
    let store = ThreadStore::new(home.clone());
    let from = from.to_string();
    let mut asked = Vec::new();
    for (id, info) in RunInfo::all(home) {
        if info.version != from || !store.is_live(id) {
            continue;
        }
        let answer = tokio::time::timeout(Duration::from_secs(3), ask(home, id, exe)).await;
        let answer = answer.unwrap_or_else(|_| Err("it doesn't answer".to_string()));
        asked.push((id, answer));
    }
    asked
}

async fn ask(home: &Home, id: ThreadId, exe: &Path) -> Result<(), String> {
    let mut hello = Hello::new("cli");
    hello.replay = false;
    // Not a client to follow
    hello.client.exe = None;
    let connection = spawn::connect(home, id, &hello)
        .await?
        .ok_or("it just stopped")?;
    let client = Client::new(connection, hello, None, None);
    let command = Command::DaemonUpgrade {
        exe: exe.to_string_lossy().into_owned(),
        allow_downgrade: true,
    };
    client
        .request(command)
        .await
        .map(|_| ())
        .map_err(|e| e.message)
}

#[cfg(test)]
mod tests;
