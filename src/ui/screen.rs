//! The terminal's modes: the one place that turns them on ([`take`]) and off ([`give_back`]), and the one way to write
//! to the screen ([`Out`]).
//!
//! A program that ends without turning them off leaves a shell nobody can use: no echo, and the mouse prints garbage.
//! So giving back needs nothing from the App, works from any thread, does nothing the second time, and never waits long.
//! A new mode is a line in [`turn_on`] and one in [`turn_off`].

use std::io::{self, Write};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, sigaction};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::queue;
use ratatui::crossterm::style::ResetColor;
use ratatui::crossterm::terminal::{
    EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode, supports_keyboard_enhancement,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Signal, kill_current_process_group};
use tokio::runtime::Runtime;
use tokio::signal::unix::{SignalKind, signal};

use super::attention;
use super::pointer::Pointer;
use crate::signals::{self, TOGETHER};

/// What ratatui draws on
pub type Terminal = ratatui::Terminal<CrosstermBackend<Out>>;

/// What has to be undone, as bits. An atomic and not a mutex: a thread that panics could be holding the mutex
static TAKEN: AtomicU8 = AtomicU8::new(0);
/// Keys come one by one and without an echo
const RAW: u8 = 1;
/// The alternate screen, and the modes in [`turn_on`]
const SCREEN: u8 = 2;
/// The keyboard flags. Taking away what wasn't added would take the flags of the program that started capy
const KEYBOARD: u8 = 4;
/// The title of the window
const TITLE: u8 = 8;

/// How long to wait for a terminal that takes nothing more (Ctrl+S, a connection that hangs) when it is given back,
/// and for being suspended
const PATIENCE: Duration = Duration::from_millis(500);

/// Take over the terminal. Also after an error, [`give_back`] has to follow. `title`: capy will set the window's title
pub fn take(title: bool) -> io::Result<Terminal> {
    // Noted before it is done: undoing something that didn't happen is harmless, the other way round is not
    TAKEN.fetch_or(RAW, Ordering::SeqCst);
    enable_raw_mode()?;
    TAKEN.fetch_or(SCREEN, Ordering::SeqCst);
    let mut out = Out::default();
    queue!(out, EnterAlternateScreen)?;
    out.flush()?;
    // Asks the terminal and waits for the answer
    let keyboard = supports_keyboard_enhancement().unwrap_or(false);
    if keyboard {
        TAKEN.fetch_or(KEYBOARD, Ordering::SeqCst);
    }
    if title {
        TAKEN.fetch_or(TITLE, Ordering::SeqCst);
    }
    turn_on(&mut out, keyboard, title)?;
    out.flush()?;
    ratatui::Terminal::new(CrosstermBackend::new(out))
}

/// Give the terminal back as it was. Errors are nobody's business here: the terminal may be gone
pub fn give_back() {
    // swap, so that of two threads only one does it. From here on Out writes nothing more
    let taken = TAKEN.swap(0, Ordering::SeqCst);
    if taken & SCREEN != 0 {
        let mut off = Vec::new();
        let _ = turn_off(&mut off, taken & KEYBOARD != 0, taken & TITLE != 0);
        let _ = write_all(&off, Some(Instant::now() + PATIENCE));
    }
    // In the background these settings are the shell's, which has its own by now, and changing them would suspend us
    if taken & RAW != 0 && in_foreground() {
        let _ = disable_raw_mode();
    }
}

/// SIGTSTP from outside (`kill -TSTP`). The process would stop at once and leave the shell a terminal that nobody can
/// use, so from here on it only tells the App's loop, which calls [`suspend`]
pub fn stops(runtime: &Runtime) -> io::Result<tokio::signal::unix::Signal> {
    listen(runtime, Signal::TSTP)
}

fn listen(runtime: &Runtime, to: Signal) -> io::Result<tokio::signal::unix::Signal> {
    // signal() needs to know its runtime
    let _inside = runtime.enter();
    signal(SignalKind::from_raw(to.as_raw()))
}

/// Suspend this process until its shell continues it. The terminal has to be given back before
pub fn suspend(runtime: &Runtime) {
    // Listen first, or the signal could come before anybody waits for it
    let Ok(mut continued) = listen(runtime, Signal::CONT) else {
        return;
    };
    let tstp = nix::sys::signal::SIGTSTP;
    let usual = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
    // SAFETY: this sets no handler of ours, only the default
    let Ok(ours) = (unsafe { sigaction(tstp, &usual) }) else {
        return;
    };
    // The whole group, as the terminal does it: a script that started capy has to stop too
    let _ = kill_current_process_group(Signal::TSTP);
    // It may take effect a moment later, and until then the terminal must stay as the shell needs it. The kernel
    // ignores the signal when there is no shell that could continue us. Then this ends by itself
    let _ = runtime.block_on(async { tokio::time::timeout(PATIENCE, continued.recv()).await });
    // SAFETY: tokio's handler, which was there before
    let _ = unsafe { sigaction(tstp, &ours) };
}

/// Taking the terminal is only for the foreground. Suspend this process until it is there (`capy &`, or `bg` after
/// it was suspended), or a signal wants it to end
pub fn wait_for_foreground(runtime: &Runtime) {
    while !in_foreground() {
        // The shell's `kill` sends SIGTERM and SIGCONT together, and the thread for signals may be the slower one.
        // Suspended again, this would never see it
        let signal = async { tokio::time::timeout(TOGETHER, signals::wait()).await };
        if runtime.block_on(signal).is_ok() {
            return;
        }
        suspend(runtime);
    }
}

fn turn_on(out: &mut impl Write, keyboard: bool, title: bool) -> io::Result<()> {
    // The terminal keeps the title it has now on a stack
    if title {
        write!(out, "\x1b[22;2t")?;
    }
    // In normal mode the terminal sends the same byte for Enter and Shift+Enter, so the program can't tell them apart.
    // Terminals that support the kitty keyboard protocol (kitty, Ghostty, WezTerm, recent iTerm2...) can turn on
    // "disambiguate" mode, so Shift+Enter carries SHIFT
    if keyboard {
        let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;
        queue!(out, PushKeyboardEnhancementFlags(flags))?;
    }
    // Have the terminal send mouse events (including the wheel) to us instead of handling them itself.
    // Side effect: the terminal's native drag selection is taken over; in Zed hold Shift while dragging to select text
    queue!(out, EnableMouseCapture)?;
    // The terminal says when its window or tab comes to the front and when it leaves it (attention.rs)
    queue!(out, EnableFocusChange)?;
    // Without this, pasted text arrives as plain key presses, and newlines in it would send like Enter.
    // With bracketed paste on, the terminal wraps the whole paste in a pair of markers and crossterm gets one
    // Event::Paste(the whole text)
    queue!(out, EnableBracketedPaste)
}

/// The reverse of [`turn_on`], and of what a frame may have left half done
fn turn_off(out: &mut impl Write, keyboard: bool, title: bool) -> io::Result<()> {
    queue!(out, EndSynchronizedUpdate, ResetColor)?;
    Pointer::Reset.write(out)?;
    if title {
        // The folder's name is what stays in a terminal without the stack, until the shell sets its own. Like Vim's
        // 'titleold'. Without it the title would go on saying "working"
        let dir = std::env::current_dir().unwrap_or_default();
        let name = attention::project_name(&dir, super::home_dir().as_deref());
        write!(out, "{}\x1b[23;2t", attention::set_title(&name))?;
    }
    queue!(
        out,
        DisableBracketedPaste,
        DisableFocusChange,
        DisableMouseCapture
    )?;
    // The alternate screen has flags of its own, so this comes before leaving it
    if keyboard {
        queue!(out, PopKeyboardEnhancementFlags)?;
    }
    queue!(out, LeaveAlternateScreen, Show)
}

fn in_foreground() -> bool {
    let group = rustix::termios::tcgetpgrp(rustix::stdio::stdin());
    // An error: it is nobody's terminal, so there is no background either
    group.map_or(true, |group| group == rustix::process::getpgrp())
}

/// Writes to the screen while it is capy's, and nowhere otherwise.
///
/// Not `io::stdout()`: its lock and its buffer belong to whoever draws. Half a frame that a panic leaves in there would
/// be printed after the terminal was given back.
#[derive(Default)]
pub struct Out(Vec<u8>);

impl Write for Out {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let result = match TAKEN.load(Ordering::SeqCst) & SCREEN {
            0 => Ok(()),
            _ => write_all(&self.0, None),
        };
        self.0.clear();
        result
    }
}

/// Write to stdout, without its lock. `until`: give up then
fn write_all(mut bytes: &[u8], until: Option<Instant>) -> io::Result<()> {
    use rustix::io::Errno;
    let out = rustix::stdio::stdout();
    while !bytes.is_empty() {
        if let Some(until) = until {
            let left = until.saturating_duration_since(Instant::now());
            match wait_for_room(Some(left)) {
                Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
                Err(Errno::INTR) => continue,
                // An error: this system can't wait for this kind of file. Then it has to be tried
                Ok(_) | Err(_) => {}
            }
        }
        match rustix::io::write(out, bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(Errno::INTR) => {}
            // Somebody else who has this terminal open made it non-blocking
            Err(Errno::AGAIN) => {
                let _ = wait_for_room(None);
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Wait until stdout takes more, or is gone. Ok(0): not in this time
fn wait_for_room(limit: Option<Duration>) -> rustix::io::Result<usize> {
    let limit = limit.and_then(|limit| Timespec::try_from(limit).ok());
    let out = rustix::stdio::stdout();
    poll(&mut [PollFd::new(&out, PollFlags::OUT)], limit.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_that_is_turned_on_is_turned_off() {
        for (keyboard, title) in [(false, true), (true, false)] {
            let (mut on, mut off) = (Vec::new(), Vec::new());
            turn_on(&mut on, keyboard, title).unwrap();
            turn_off(&mut off, keyboard, title).unwrap();
            let [on, off] = [on, off].map(|bytes| String::from_utf8(bytes).unwrap());
            let modes: Vec<&str> = on
                .split("\x1b[?")
                .filter_map(|mode| mode.strip_suffix('h'))
                .collect();
            assert!(modes.len() > 3, "{on:?}");
            for mode in modes {
                assert!(off.contains(&format!("\x1b[?{mode}l")), "{mode}: {off:?}");
            }
            // The keyboard flags are a stack
            assert_eq!(on.contains("\x1b[>1u"), keyboard, "{on:?}");
            assert_eq!(off.contains("\x1b[<1u"), keyboard, "{off:?}");
            // So are the titles
            assert_eq!(on.contains("\x1b[22;2t"), title, "{on:?}");
            assert_eq!(off.contains("\x1b[23;2t"), title, "{off:?}");
            assert_eq!(off.contains("\x1b]2;"), title, "{off:?}");
        }
    }

    #[test]
    fn nothing_is_written_to_a_terminal_that_is_not_taken() {
        // Tests run without one, and this would show in their output
        let mut out = Out::default();
        out.write_all(b"\x1b[?1049h").unwrap();
        out.flush().unwrap();
        assert!(out.0.is_empty());
        give_back();
    }
}
