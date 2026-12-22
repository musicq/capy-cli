//! `capy threads stop ID [--force]`: end the process that hosts a thread. A running turn is cancelled, as with Esc.
//!
//! Normally the process is asked over its socket. With `--force`, one that doesn't answer gets SIGTERM and then SIGKILL;
//! the thread is repaired when it is next opened, as after a crash.

use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process};

use super::files::{self, RunInfo};
use super::spawn;
use crate::client::Client;
use crate::proto::Hello;
use crate::session::Command;
use crate::thread::{ThreadId, ThreadStore};

/// How long the process may take to answer, and to be gone after it was told to
const PATIENCE: Duration = Duration::from_secs(10);
/// The same with `--force`, before each stronger means
const LESS_PATIENCE: Duration = Duration::from_secs(3);
/// Long enough for a process that just took the thread's lock to replace a dead one's run file
const SETTLE: Duration = Duration::from_millis(200);

/// Stop the thread's process and wait until it let go of the thread. The line to print, or the problem
pub fn stop(store: &ThreadStore, id: ThreadId, force: bool) -> Result<String, String> {
    let runtime = tokio::runtime::Runtime::new()
        .map_err(|e| format!("couldn't start the async runtime: {e}"))?;
    runtime.block_on(run(store, id, force))
}

async fn run(store: &ThreadStore, id: ThreadId, force: bool) -> Result<String, String> {
    let short = id.short();
    if !store.is_live(id) {
        return Ok(format!("Thread {short} isn't running"));
    }
    let patience = if force { LESS_PATIENCE } else { PATIENCE };
    let asked = tokio::time::timeout(patience, ask(store, id)).await;
    if matches!(asked, Ok(Ok(()))) && freed(store, id, patience).await {
        return Ok(format!("Stopped thread {short}"));
    }
    if !store.is_live(id) {
        return Ok(format!("Stopped thread {short}"));
    }
    let Some(info) = settled(store, id).await else {
        return Err(format!(
            "thread {short} is open in a capy that runs without a background process. Quit it there"
        ));
    };
    if !force {
        let why = match asked {
            Ok(Err(problem)) => format!(" ({problem})"),
            _ => String::new(),
        };
        return Err(format!(
            "the process running thread {short} (pid {}) doesn't answer{why}. To end it anyway: capy threads stop {short} --force",
            info.pid
        ));
    }
    let pid = i32::try_from(info.pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| format!("the run file of thread {short} names no process"))?;
    for signal in [Signal::TERM, Signal::KILL] {
        // Its lock is held, so it was alive a moment ago. If it just ended, the signal finds nothing
        if let Err(e) = kill_process(pid, signal)
            && e != rustix::io::Errno::SRCH
        {
            return Err(format!("couldn't stop process {pid:?}: {e}"));
        }
        if freed(store, id, patience).await {
            // SIGKILL leaves its files behind
            files::sweep(store.home(), store);
            return Ok(format!("Stopped thread {short} (pid {})", info.pid));
        }
    }
    Err(format!("process {} doesn't end", info.pid))
}

/// Ask the process over its socket. No way back is needed: the connection ends with the process
async fn ask(store: &ThreadStore, id: ThreadId) -> Result<(), String> {
    let mut hello = Hello::new("cli");
    hello.replay = false;
    // Not a client to follow
    hello.client.exe = None;
    let connection = spawn::connect(store.home(), id, &hello)
        .await?
        .ok_or("it doesn't listen")?;
    let client = Client::new(connection, hello, None, None);
    client
        .request(Command::DaemonShutdown { force: true })
        .await
        .map(drop)
        .map_err(|e| e.message)
}

async fn freed(store: &ThreadStore, id: ThreadId, limit: Duration) -> bool {
    let freed = async {
        while store.is_live(id) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(limit, freed).await.is_ok()
}

/// The run file of the thread's living owner. A new owner first locks the thread and then replaces the file, so one that
/// doesn't change for a moment while the thread is locked isn't a dead process's
async fn settled(store: &ThreadStore, id: ThreadId) -> Option<RunInfo> {
    let before = RunInfo::read(store.home(), id)?;
    tokio::time::sleep(SETTLE).await;
    let after = RunInfo::read(store.home(), id)?;
    (before.pid == after.pid && store.is_live(id)).then_some(after)
}
