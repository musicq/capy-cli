//! What a live daemon has under `run/`: the socket and `<id>.json`. Both are only hints; the lock says who owns the
//! thread (section 1.3). A daemon that exits in order removes them, and those of one that couldn't are removed by
//! the thread's next owner, or by the next daemon to start ([`sweep`]).

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::paths::{self, Home};
use crate::proto::{PROTOCOL, Range, VERSION};
use crate::session::State;
use crate::thread::{ThreadId, ThreadStore, now_ms};

/// `run/<id>.json`: for listings, for clients (where the socket is), and for the updater, which keeps the version
/// of every live daemon (update/install.rs)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunInfo {
    pub thread: ThreadId,
    pub pid: u32,
    pub version: String,
    pub protocol: Range,
    pub socket: PathBuf,
    pub state: State,
    /// Background tasks that run
    #[serde(default)]
    pub tasks: usize,
    pub started_ms: u64,
    /// The version this process is about to become, until that one has shown that it runs. If it is still here when the
    /// thread's next owner comes, that version died while it started
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switching: Option<Version>,
}

impl RunInfo {
    pub fn read(home: &Home, id: ThreadId) -> Option<Self> {
        serde_json::from_slice(&fs::read(home.run_info_file(id)).ok()?).ok()
    }

    /// Every one there is, also those of dead daemons
    pub fn all(home: &Home) -> Vec<(ThreadId, Self)> {
        let ids = with_run_file(home).into_iter();
        ids.filter_map(|id| Some((id, Self::read(home, id)?)))
            .collect()
    }
}

/// The threads that have a run file. Other names there (`ui-<pid>.json`) aren't a daemon's
pub fn with_run_file(home: &Home) -> Vec<ThreadId> {
    let entries = fs::read_dir(home.run_dir()).into_iter().flatten();
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| path.file_stem()?.to_str()?.parse().ok())
        .collect()
}

/// The daemon's own two files. They go when this is dropped, so also when the daemon fails to start: drop it before
/// the lock
pub struct RunFiles {
    path: PathBuf,
    info: RunInfo,
    /// See [`RunInfo::switching`]
    died_switching: Option<Version>,
}

impl RunFiles {
    /// Clear what a dead daemon left and write the run file. The caller holds the thread's lock
    pub fn claim(home: &Home, id: ThreadId) -> io::Result<Self> {
        let before = RunInfo::read(home, id);
        remove_stale(home, id);
        let files = Self {
            died_switching: before.and_then(|info| info.switching),
            path: home.run_info_file(id),
            info: RunInfo {
                thread: id,
                pid: std::process::id(),
                version: VERSION.to_string(),
                protocol: PROTOCOL,
                socket: home.socket_path(id)?,
                state: State::Idle,
                tasks: 0,
                started_ms: now_ms(),
                switching: None,
            },
        };
        write(&files.path, &files.info)?;
        Ok(files)
    }

    /// Take over the files of the image this process had before (daemon/upgrade.rs). The socket stays as it is: this
    /// process already listens on it
    pub fn adopt(home: &Home, id: ThreadId) -> io::Result<Self> {
        let before = RunInfo::read(home, id);
        let files = Self {
            died_switching: None,
            path: home.run_info_file(id),
            info: RunInfo {
                thread: id,
                pid: std::process::id(),
                version: VERSION.to_string(),
                protocol: PROTOCOL,
                socket: match &before {
                    Some(info) => info.socket.clone(),
                    None => home.socket_path(id)?,
                },
                state: State::Idle,
                tasks: 0,
                started_ms: before.as_ref().map_or_else(now_ms, |info| info.started_ms),
                switching: before.and_then(|info| info.switching),
            },
        };
        write(&files.path, &files.info)?;
        Ok(files)
    }

    pub fn socket(&self) -> &Path {
        &self.info.socket
    }

    /// Bind the socket, for this user only. Its directory is 0700, so nobody else gets at it before the chmod
    /// either. (Not with a umask: the tools of this process would inherit it for the user's files)
    pub fn listen(&self) -> io::Result<UnixListener> {
        let listener = UnixListener::bind(&self.info.socket)?;
        fs::set_permissions(&self.info.socket, fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }

    /// The version the thread's last owner died of
    pub fn died_switching(&self) -> Option<&Version> {
        self.died_switching.as_ref()
    }

    pub fn is_switching(&self) -> bool {
        self.info.switching.is_some()
    }

    /// Before this process becomes another version, and again when that is over
    pub async fn set_switching(&mut self, version: Option<&Version>) {
        if self.info.switching.as_ref() != version {
            self.info.switching = version.cloned();
            self.save().await;
        }
    }

    /// Record a new state. A failure only makes listings out of date
    pub async fn set_state(&mut self, state: State, tasks: usize) {
        if (self.info.state, self.info.tasks) != (state, tasks) {
            self.info.state = state;
            self.info.tasks = tasks;
            self.save().await;
        }
    }

    async fn save(&self) {
        let (path, info) = (self.path.clone(), self.info.clone());
        if let Ok(Err(e)) = tokio::task::spawn_blocking(move || write(&path, &info)).await {
            tracing::warn!("couldn't update the run file: {e}");
        }
    }

    /// Before the lock is released
    pub fn remove(self) {}
}

impl Drop for RunFiles {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.info.socket);
        let _ = fs::remove_file(&self.path);
    }
}

fn write(path: &Path, info: &RunInfo) -> io::Result<()> {
    let bytes = serde_json::to_vec(info).map_err(io::Error::other)?;
    paths::replace_private(path, &bytes)
}

/// Remove a thread's socket and run file. Only with its lock held: then no live process owns them. The recorded
/// socket is only removed where capy puts sockets, whatever a damaged file says
fn remove_stale(home: &Home, id: ThreadId) {
    let name = format!("{id}.sock");
    if let Some(info) = RunInfo::read(home, id)
        && info
            .socket
            .file_name()
            .is_some_and(|file| file == name.as_str())
    {
        let _ = fs::remove_file(&info.socket);
    }
    if let Ok(socket) = home.socket_path(id) {
        let _ = fs::remove_file(socket);
    }
    let _ = fs::remove_file(home.run_info_file(id));
}

/// Remove the files of daemons that died without cleaning up (kill -9, a reboot). A thread whose lock is free has
/// no daemon, and taking the lock makes sure none starts meanwhile
pub fn sweep(home: &Home, store: &ThreadStore) {
    for id in with_run_file(home) {
        if store.is_live(id) {
            continue;
        }
        if let Ok(_lock) = store.lock(id) {
            tracing::info!(
                "removed the files a dead daemon left for thread {}",
                id.short()
            );
            remove_stale(home, id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::tests::mode;

    fn home() -> (tempfile::TempDir, Home, ThreadStore) {
        // Short, so the socket fits in run/
        let dir = tempfile::Builder::new()
            .prefix("cp")
            .tempdir_in("/tmp")
            .unwrap();
        let home = Home::new(dir.path().join("h"));
        let store = ThreadStore::new(home.clone());
        (dir, home, store)
    }

    #[tokio::test]
    async fn a_daemons_files_are_private_and_go_away() {
        let (_dir, home, store) = home();
        let id = ThreadId::new();
        let _lock = store.lock(id).unwrap();
        let mut files = RunFiles::claim(&home, id).unwrap();
        let _listener = files.listen().unwrap();
        assert_eq!(files.socket(), home.socket_file(id));
        assert_eq!(mode(files.socket()), 0o600);
        assert_eq!(mode(&home.run_info_file(id)), 0o600);
        assert_eq!(mode(&home.run_dir()), 0o700);
        files.set_state(State::Running, 1).await;
        let info = RunInfo::read(&home, id).unwrap();
        assert_eq!((info.pid, info.state), (std::process::id(), State::Running));
        // What the updater's garbage collection reads
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(home.run_info_file(id)).unwrap()).unwrap();
        assert_eq!(json["version"], VERSION);
        files.remove();
        assert!(!home.run_info_file(id).exists() && !home.socket_file(id).exists());
    }

    #[test]
    fn leftovers_of_dead_daemons_are_swept_and_live_ones_kept() {
        let (_dir, home, store) = home();
        let [dead, live] = [ThreadId::new(), ThreadId::new()];
        let live_lock = store.lock(live).unwrap();
        for id in [dead, live] {
            let files = RunFiles::claim(&home, id).unwrap();
            // Dropping a listener leaves its socket file. The rest of the crash: nothing cleans up
            drop(files.listen().unwrap());
            std::mem::forget(files);
        }
        let other = home.ui_state_file(42);
        fs::write(&other, "{}").unwrap();
        sweep(&home, &store);
        assert!(!home.run_info_file(dead).exists() && !home.socket_file(dead).exists());
        assert!(home.run_info_file(live).exists() && home.socket_file(live).exists());
        assert!(other.exists());
        assert!(!home.lock_file(dead).exists());
        // Its next owner clears them the same way, and can bind
        drop(live_lock);
        let _lock = store.lock(live).unwrap();
        RunFiles::claim(&home, live).unwrap().listen().unwrap();
    }

    #[test]
    fn a_run_file_cannot_name_another_file_for_removal() {
        let (dir, home, store) = home();
        let id = ThreadId::new();
        let _lock = store.lock(id).unwrap();
        let precious = dir.path().join("precious");
        fs::write(&precious, "x").unwrap();
        let files = RunFiles::claim(&home, id).unwrap();
        let mut info = files.info.clone();
        info.socket = precious.clone();
        write(&files.path, &info).unwrap();
        remove_stale(&home, id);
        assert!(precious.exists() && !home.run_info_file(id).exists());
    }
}
