//! SIGTERM, SIGHUP and SIGINT (`kill`, a window that is closed, a CI job that takes too long, Ctrl+C at `capy -p`). The
//! TUI leaves as it does at Ctrl+C, but asks nothing. `capy -p` cancels its turn and still prints the result. Both exit
//! with 128 + the signal.
//!
//! The first one only tells whoever waits for it here. A second one, or a process that doesn't get out in time, ends
//! here. So this has a thread of its own: the main one may wait for something, like a pipe that nobody reads, and
//! crossterm's reader keeps a thread of the App's runtime busy for ever when the terminal is gone.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, PoisonError};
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
/// The App is on its way out by itself, so that there is nothing left to ask it
static LEAVING: AtomicBool = AtomicBool::new(false);

/// Whose Ctrl+C it is, see [`leave_interrupts`]
static INTERRUPTS: Mutex<Interrupts> = Mutex::new(Interrupts::Ours);

enum Interrupts {
    Ours,
    Theirs,
    /// Theirs until then
    Until(Instant),
}

/// As long as this lives, SIGINT is for another program that has the terminal: Ctrl+C reaches all of the group. A
/// little longer even, as the one that ended it may be on its way to this process
pub struct Left(());

pub fn leave_interrupts() -> Left {
    *INTERRUPTS.lock().unwrap_or_else(PoisonError::into_inner) = Interrupts::Theirs;
    Left(())
}

impl Drop for Left {
    fn drop(&mut self) {
        let until = Interrupts::Until(Instant::now() + TOGETHER);
        *INTERRUPTS.lock().unwrap_or_else(PoisonError::into_inner) = until;
    }
}

fn is_ours() -> bool {
    match *INTERRUPTS.lock().unwrap_or_else(PoisonError::into_inner) {
        Interrupts::Ours => true,
        Interrupts::Theirs => false,
        Interrupts::Until(until) => Instant::now() > until,
    }
}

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
        let interrupt = async {
            interrupt.recv().await;
            while !is_ours() {
                interrupt.recv().await;
            }
        };
        let kind = tokio::select! {
            _ = hangup => SignalKind::hangup(),
            () = interrupt => SignalKind::interrupt(),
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

/// Kill the commands and MCP servers of this process, and git for the record, whatever its other threads do. It has to
/// exit right after
pub fn stop_children() {
    crate::shell::stop_all();
    crate::mcp::kill_all();
    std::mem::forget(crate::undo::git::stop_all());
}

/// The App leaves. If no signal told it to, one that comes now means that it takes too long. After a signal this says
/// nothing: the thread for signals may look only now, and would take the App's leaving for a reason to end it
pub fn leaving() {
    if !came() {
        LEAVING.store(true, Ordering::SeqCst);
    }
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
        // The App leaves because of them. That is no reason to end it at the first one
        assert!(came());
        leaving();
        assert_eq!(last(&[terminate, interrupt]).await, interrupt);
    }

    #[test]
    fn an_interrupt_is_the_other_programs_while_it_runs_and_a_moment_longer() {
        let left = leave_interrupts();
        assert!(!is_ours());
        drop(left);
        assert!(!is_ours());
        *INTERRUPTS.lock().unwrap() = Interrupts::Until(Instant::now() - TOGETHER);
        assert!(is_ours());
    }
}
