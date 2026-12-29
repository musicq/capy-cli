//! SIGTERM, SIGHUP and SIGINT (`kill`, a window that is closed, a CI job that takes too long, Ctrl+C at `capy -p`). The
//! TUI leaves as it does at Ctrl+C, but asks nothing. `capy -p` cancels its turn and still prints the result. Both exit
//! with 128 + the signal.
//!
//! The first one only tells whoever waits for it here. A second one, or a process that doesn't get out in time, ends
//! here. So this has a thread of its own: the main one may wait for something, like a pipe that nobody reads, and
//! crossterm's reader keeps a thread of the App's runtime busy for ever when the terminal is gone.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Notify;
use tokio::time::Instant;

/// How long leaving may take after the first signal. Stopping a running turn with its commands and the MCP servers
/// takes up to two seconds each. Systems that shut down wait about ten
const LIMIT: Duration = Duration::from_secs(6);

/// Signals that come so close together are one: GNU `timeout` sends its signal to the process and then to its group.
/// Nobody presses Ctrl+C again so soon
pub const TOGETHER: Duration = Duration::from_millis(200);

/// The first signal that came. 0: none
static CAME: AtomicU8 = AtomicU8::new(0);
/// Wakes the one that waits
static NEWS: Notify = Notify::const_new();
/// The App is on its way out, so that there is nothing left to ask it
static LEAVING: AtomicBool = AtomicBool::new(false);

/// From here on signals no longer end the process by themselves. `before_exit`: what to do first when it ends here
pub fn watch(before_exit: fn()) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // signal() needs to know its runtime
    let inside = runtime.enter();
    // Who starts capy with `nohup` wants it to go on
    let mut hangup = match is_ignored(nix::libc::SIGHUP) {
        true => None,
        false => Some(signal(SignalKind::hangup())?),
    };
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    drop(inside);
    let next = async move || {
        let hangup = async {
            match &mut hangup {
                Some(hangup) => hangup.recv().await,
                None => std::future::pending().await,
            }
        };
        let kind = tokio::select! {
            _ = hangup => SignalKind::hangup(),
            _ = interrupt.recv() => SignalKind::interrupt(),
            _ = terminate.recv() => SignalKind::terminate(),
        };
        // They are 1, 2 and 15
        kind.as_raw_value() as u8
    };
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let signal = runtime.block_on(last(next));
            before_exit();
            stop_children();
            std::process::exit(128 + i32::from(signal))
        })?;
    Ok(())
}

/// Whether the one who started this process had it ignore the signal
fn is_ignored(signal: i32) -> bool {
    // SAFETY: a C struct of numbers, and without a new action the call only fills it in
    unsafe {
        let mut action: nix::libc::sigaction = std::mem::zeroed();
        nix::libc::sigaction(signal, std::ptr::null(), &mut action) == 0
            && action.sa_sigaction == nix::libc::SIG_IGN
    }
}

/// Tell the one that waits about the first signal. Returns the one to exit with when there is no more waiting
async fn last(mut next: impl AsyncFnMut() -> u8) -> u8 {
    let first = next().await;
    CAME.store(first, Ordering::SeqCst);
    NEWS.notify_one();
    if LEAVING.load(Ordering::SeqCst) {
        return first;
    }
    let came = Instant::now();
    let limit = came + LIMIT;
    loop {
        match tokio::time::timeout_at(limit, next()).await {
            Err(_) => return first,
            // A window that is closed says so twice: once the kernel, once the shell in it. Nobody is impatient
            Ok(again) if again == first && first == SignalKind::hangup().as_raw_value() as u8 => {}
            Ok(again) if again == first && came.elapsed() < TOGETHER => {}
            Ok(second) => return second,
        }
    }
}

/// Kill the commands and MCP servers of this process, whatever its other threads do. It has to exit right after
pub fn stop_children() {
    crate::shell::stop_all();
    crate::mcp::kill_all();
}

/// The App leaves by itself. A signal that comes now means that it takes too long
pub fn leaving() {
    LEAVING.store(true, Ordering::SeqCst);
}

/// What to exit with, once a signal has come
pub fn exit_code() -> Option<u8> {
    match CAME.load(Ordering::SeqCst) {
        0 => None,
        signal => Some(128 + signal),
    }
}

pub fn came() -> bool {
    CAME.load(Ordering::SeqCst) != 0
}

/// Wait for the first one. For one waiter
pub async fn wait() {
    while !came() {
        NEWS.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_second_signal_is_impatience_but_some_come_twice() {
        let [hangup, interrupt, terminate] = [1, 2, 15];
        let last = async |signals: &[u8]| {
            let mut signals = signals.iter().copied();
            last(async || signals.next().expect("no signal is left")).await
        };
        assert_eq!(last(&[terminate, interrupt]).await, interrupt);
        // `timeout` sends it twice at once
        assert_eq!(last(&[terminate, terminate, interrupt]).await, interrupt);
        assert_eq!(last(&[hangup, hangup, hangup, terminate]).await, terminate);
        assert!(came());
    }
}
