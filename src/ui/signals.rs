//! SIGTERM, SIGHUP and SIGINT from outside (`kill`, a window that is closed). The TUI leaves as it does at Ctrl+C, but
//! asks nothing, and exits with 128 + the signal.
//!
//! The first one only tells the App's loop. A second one, or a loop that doesn't get out in time, ends the process
//! here. So this has a thread of its own: the App's may wait for something, and crossterm's reader keeps a thread of the
//! App's runtime busy for ever when the terminal is gone.

use std::io;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::screen;

/// How long leaving may take after the first signal. Stopping a running turn with its commands and the MCP servers
/// takes up to two seconds each. Systems that shut down wait about ten
const LIMIT: Duration = Duration::from_secs(6);

/// The first signal that came. 0: none
static CAME: AtomicU8 = AtomicU8::new(0);
/// Wakes the App's loop
static NEWS: Notify = Notify::const_new();
/// The App is on its way out, so that there is nothing left to ask it
static LEAVING: AtomicBool = AtomicBool::new(false);

/// From here on signals no longer end the process by themselves
pub fn watch() -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // signal() needs to know its runtime
    let inside = runtime.enter();
    let mut hangup = signal(SignalKind::hangup())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    drop(inside);
    let next = async move || {
        let kind = tokio::select! {
            _ = hangup.recv() => SignalKind::hangup(),
            _ = interrupt.recv() => SignalKind::interrupt(),
            _ = terminate.recv() => SignalKind::terminate(),
        };
        // They are 1, 2 and 15
        kind.as_raw_value() as u8
    };
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || end_now(runtime.block_on(last(next))))?;
    Ok(())
}

/// Tell the loop about the first signal. Returns the one to exit with when there is no more waiting
async fn last(mut next: impl AsyncFnMut() -> u8) -> u8 {
    let first = next().await;
    CAME.store(first, Ordering::SeqCst);
    NEWS.notify_one();
    if LEAVING.load(Ordering::SeqCst) {
        return first;
    }
    let limit = Instant::now() + LIMIT;
    loop {
        match tokio::time::timeout_at(limit, next()).await {
            Err(_) => return first,
            // A window that is closed says so twice: once the kernel, once the shell in it. Nobody is impatient
            Ok(again) if again == first && first == SignalKind::hangup().as_raw_value() as u8 => {}
            Ok(second) => return second,
        }
    }
}

/// End the process whatever its other threads do
fn end_now(signal: u8) -> ! {
    screen::give_back();
    crate::shell::stop_all();
    std::process::exit(128 + i32::from(signal))
}

/// The App leaves by itself. A signal that comes now means that it takes too long
pub fn leaving() {
    LEAVING.store(true, Ordering::SeqCst);
}

/// What to exit with, once a signal has come
pub fn exit_code() -> Option<ExitCode> {
    match CAME.load(Ordering::SeqCst) {
        0 => None,
        signal => Some(ExitCode::from(128 + signal)),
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
    async fn a_second_signal_is_impatience_but_a_window_closes_twice() {
        let [hangup, interrupt, terminate] = [1, 2, 15];
        let last = async |signals: &[u8]| {
            let mut signals = signals.iter().copied();
            last(async || signals.next().expect("no signal is left")).await
        };
        assert_eq!(last(&[terminate, terminate]).await, terminate);
        assert_eq!(last(&[terminate, interrupt]).await, interrupt);
        assert_eq!(last(&[hangup, hangup, hangup, terminate]).await, terminate);
        assert!(came());
    }
}
