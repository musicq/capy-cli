//! How commands use ssh keys without being able to read them (docs/design/sandbox.md, section 5).
//!
//! ssh prints lines of a file it is told to take for its config (`ssh -F`), and ssh-keygen prints keys, so opening a key
//! file only for these programs keeps it from nobody. An agent signs with a key and never gives it away. If the user's
//! has keys, commands get that. If not, capy starts one of its own with the keys that have no password, and commands get
//! that. The files stay closed.
//!
//! capy never gives a key with a password to a program: that could make it ask for the password. On macOS, where the
//! system's ssh takes passwords from the keychain, those files are open to the ssh programs, as long as no agent has a
//! key. What can be printed then is of no use without the password.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use rustix::process::{Pid, Signal};

/// What there is to use
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ssh {
    /// Sockets of the user's agents: `$SSH_AUTH_SOCK`, and those that the config names
    pub agents: Vec<PathBuf>,
    /// Private keys: those that ssh takes by itself, and those that the config names
    pub plain: Vec<PathBuf>,
    pub locked: Vec<PathBuf>,
    /// `ssh-agent` and `ssh-add`
    pub agent: PathBuf,
    pub add: PathBuf,
    /// capy's folder for sockets, where commands can't put another one in their place
    pub run: PathBuf,
}

/// Which keys commands get to use
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keys {
    /// Those in an agent of the user's
    Agent,
    /// Those without a password, in an agent of capy's
    Plain,
    /// Those with a password, if the system's ssh knows it
    Locked,
    None,
}

/// Keys that ssh looks for without a config
pub const NAMES: &[&str] = &[
    "id_rsa",
    "id_ecdsa",
    "id_ecdsa_sk",
    "id_ed25519",
    "id_ed25519_sk",
];

/// A private key, and whether it has a password. None: something else
pub fn is_locked(path: &Path) -> Option<bool> {
    let mut text = String::new();
    let file = std::fs::File::open(path).ok()?;
    file.take(4096).read_to_string(&mut text).ok()?;
    let mut lines = text
        .lines()
        .skip_while(|line| !line.starts_with("-----BEGIN "));
    let first = lines.next()?;
    if !first.contains("PRIVATE KEY-----") {
        return None;
    }
    if first.contains(" OPENSSH ") {
        // "openssh-key-v1", and "none" as the name of the cipher
        let body: String = lines.take(2).collect();
        return Some(!body.starts_with("b3BlbnNzaC1rZXktdjEAAAAABG5vbmU"));
    }
    Some(first.contains("ENCRYPTED") || text.contains("Proc-Type: 4,ENCRYPTED"))
}

/// How many keys the agent at this socket has. None: there is no agent
fn count(socket: &Path) -> io::Result<Option<u32>> {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return Ok(None);
    };
    let patience = Some(Duration::from_secs(1));
    stream.set_read_timeout(patience)?;
    stream.set_write_timeout(patience)?;
    // The protocol of OpenSSH's agent: a length, then "request identities", answered with "identities" and their number
    stream.write_all(&[0, 0, 0, 1, 11])?;
    let mut answer = [0; 9];
    stream.read_exact(&mut answer)?;
    match answer {
        [_, _, _, _, 12, count @ ..] => Ok(Some(u32::from_be_bytes(count))),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

/// Whether one of the user's agents has a key. One that doesn't answer may wait for its user, so it counts as one that
/// has, and none is asked for each command
fn has_keys(agents: &[PathBuf]) -> bool {
    const FOR: Duration = Duration::from_secs(60);
    static LAST: Mutex<Option<(PathBuf, Instant)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((agent, at)) = &*last
        && at.elapsed() < FOR
        && agents.contains(agent)
        && agent.exists()
    {
        return true;
    }
    let has = |agent: &&PathBuf| match count(agent) {
        Ok(count) => count.is_some_and(|count| count > 0),
        Err(_) => true,
    };
    *last = agents
        .iter()
        .find(has)
        .map(|agent| (agent.clone(), Instant::now()));
    last.is_some()
}

impl Ssh {
    pub fn keys(&self) -> Keys {
        if has_keys(&self.agents) {
            Keys::Agent
        } else if !self.plain.is_empty() {
            Keys::Plain
        } else if !self.locked.is_empty() && cfg!(target_os = "macos") {
            Keys::Locked
        } else {
            Keys::None
        }
    }

    /// The socket of capy's own agent, with the keys that have no password
    pub fn own_agent(&self) -> Option<PathBuf> {
        // One for each folder of capy's: outside the tests there is a single one
        static OWN: Mutex<BTreeMap<PathBuf, Own>> = Mutex::new(BTreeMap::new());
        let mut own = OWN.lock().unwrap_or_else(PoisonError::into_inner);
        let keys = dated(&self.plain);
        // A command can take keys out of it, or lock it
        let works = |own: &&Own| {
            own.keys == keys && matches!(count(&own.socket), Ok(Some(count)) if count > 0)
        };
        if let Some(own) = own.get(&self.run).filter(works) {
            return Some(own.socket.clone());
        }
        // First the end of the old one
        own.remove(&self.run);
        match self.start(keys) {
            Ok(started) => {
                let socket = started.socket.clone();
                own.insert(self.run.clone(), started);
                Some(socket)
            }
            Err(e) => {
                tracing::warn!("couldn't start an ssh agent: {e}");
                None
            }
        }
    }

    fn start(&self, keys: Vec<(PathBuf, Option<SystemTime>)>) -> io::Result<Own> {
        crate::paths::create_private_dir_all(&self.run)?;
        crate::paths::check_strict_private_dir(&self.run)?;
        sweep(&self.run);
        let id = uuid::Uuid::now_v7().simple().to_string();
        let socket = self.run.join(format!("{AGENT}{}", &id[id.len() - 8..]));
        // It ends when capy does, however that ends: then nobody holds the other end of the pipe. A command must not
        // make it load a library, or put a program in a folder of `PATH` that the shell takes: both would run outside
        // the sandbox. So only what the shell has built in; the agent removes its socket itself
        let script = "\"$0\" -D -P none -a \"$1\" >/dev/null 2>&1 & agent=$!; while read -r _; do :; done; kill $agent";
        let mut command = quiet("/bin/sh".as_ref());
        command.args(["-c", script]).arg(&self.agent).arg(&socket);
        let mut child = crate::start::spawn(command.stdin(Stdio::piped()))?;
        let own = Own {
            socket,
            keys,
            input: child.stdin.take(),
            child,
        };
        let started = Instant::now();
        while !matches!(count(&own.socket), Ok(Some(_))) {
            if started.elapsed() > Duration::from_secs(3) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut add = quiet(&self.add);
        add.arg("-q").args(&self.plain);
        add.env(super::env::SSH_AGENT, &own.socket);
        let mut adding = crate::start::spawn(&mut add)?;
        // One that can't be added, because others may read the file, doesn't keep the rest out
        while adding.try_wait()?.is_none() {
            if started.elapsed() > Duration::from_secs(6) {
                let _ = adding.kill();
                let _ = adding.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        match count(&own.socket)? {
            Some(count) if count > 0 => Ok(own),
            _ => Err(io::Error::other("it took none of the keys")),
        }
    }
}

/// The name of its socket up to a random part
const AGENT: &str = "agent-";

/// Sockets of agents that didn't end in order
fn sweep(run: &Path) {
    for entry in std::fs::read_dir(run).into_iter().flatten().flatten() {
        let is_ours = entry.file_name().to_string_lossy().starts_with(AGENT);
        let is_dead = |path: &Path| {
            let refused = UnixStream::connect(path).err();
            refused.is_some_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
        };
        if is_ours && is_dead(&entry.path()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn dated(keys: &[PathBuf]) -> Vec<(PathBuf, Option<SystemTime>)> {
    let changed = |path: &PathBuf| path.metadata().and_then(|meta| meta.modified()).ok();
    keys.iter()
        .map(|path| (path.clone(), changed(path)))
        .collect()
}

/// A program that can't ask for anything: no terminal, and no window either
fn quiet(program: &Path) -> Command {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(program);
    command
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("SSH_ASKPASS")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: one system call between fork and exec
    unsafe {
        command.pre_exec(|| rustix::process::setsid().map(drop).map_err(io::Error::from));
    }
    command
}

/// capy's agent
struct Own {
    socket: PathBuf,
    /// Its keys, and when their files were changed
    keys: Vec<(PathBuf, Option<SystemTime>)>,
    input: Option<ChildStdin>,
    child: Child,
}

impl Drop for Own {
    fn drop(&mut self) {
        // The end of its input ends it, but another program may have got hold of that. All of its group are ours
        self.input = None;
        if let Some(group) = i32::try_from(self.child.id()).ok().and_then(Pid::from_raw) {
            let _ = rustix::process::kill_process_group(group, Signal::TERM);
        }
        let _ = self.child.wait();
    }
}
