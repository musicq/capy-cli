//! A panic in the TUI: a mistake in capy. The report goes into a file, and the terminal stays usable.
//!
//! In the main thread it is the end: first the terminal is given back, then a message says where the report is and how
//! to go on with the thread. Elsewhere only one task is lost and the screen goes on being drawn, so nothing may be
//! printed; a toast names the report.
//!
//! The hook runs in the thread that panics, whatever that was doing. So it needs nothing from the App, and doesn't wait
//! for a lock that this thread could be holding.

use std::backtrace::Backtrace;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, SystemTime};

use tokio::sync::Notify;

use super::{goodbye, home_dir, screen, tilde};
use crate::llm::scripted;
use crate::paths::{self, Home};
use crate::thread::{ThreadId, ThreadStore};

/// How many reports are kept
const KEPT: usize = 10;
/// How many of them can be from the same second. A task that panics again and again says nothing new
const PER_SECOND: usize = 5;
/// How long the main thread may take to clean up after its panic
const LIMIT: Duration = Duration::from_secs(5);
/// What the process exits with after a panic in the main thread, as any Rust program
const EXIT: i32 = 101;

/// The main thread has panicked already
static OVER: AtomicBool = AtomicBool::new(false);
/// The saved thread that is open
static THREAD: Mutex<Option<(ThreadStore, ThreadId)>> = Mutex::new(None);
/// The newest report of another thread's panic, for the toast
static NEWS: Mutex<Option<String>> = Mutex::new(None);
/// Wakes the App's loop
static WAKE: Notify = Notify::const_new();

/// From here on panics are reported. Call it in the main thread
pub fn catch() {
    let main = std::thread::current().id();
    let terminal = terminal();
    std::panic::set_hook(Box::new(move |panic| {
        if std::thread::current().id() == main {
            in_main(panic, &terminal);
        } else if let Ok(file) = report(panic, &terminal) {
            if let Some(mut news) = try_lock(&NEWS) {
                *news = Some(file);
            }
            WAKE.notify_one();
        }
    }));
}

fn in_main(panic: &PanicHookInfo, terminal: &str) {
    screen::give_back();
    if OVER.swap(true, Ordering::SeqCst) {
        // Something panicked while the first panic was cleaned up. Rust would abort, and leave the commands running
        end_now();
    }
    // Cleaning up drops the App, and that could wait for a task that doesn't end
    let _ = std::thread::Builder::new().spawn(|| {
        std::thread::sleep(LIMIT);
        end_now();
    });
    let what = report(panic, terminal).unwrap_or_else(|_| panic.to_string());
    let command = try_lock(&THREAD).and_then(|thread| {
        let (store, id) = thread.as_ref()?;
        goodbye::command(store, *id, home_dir().as_deref())
    });
    // Not eprintln!, which panics when the terminal is gone
    let _ = io::stderr().write_all(message(&what, command.as_deref()).as_bytes());
}

fn end_now() -> ! {
    crate::signals::stop_children();
    std::process::exit(EXIT)
}

fn message(what: &str, command: Option<&str>) -> String {
    let mut text = "capy crashed. This is a mistake in capy.".to_string();
    if command.is_some() {
        text.push_str(" Your thread is saved.");
    }
    let _ = write!(text, "\nWhat happened:             {what}\n");
    if let Some(command) = command {
        let _ = writeln!(text, "To continue this thread:   {command}");
    }
    text
}

/// The App shows another thread. `thread`: None if nobody could open it again
pub fn thread_is(thread: Option<(ThreadStore, ThreadId)>) {
    *crate::shell::lock(&THREAD) = thread;
}

/// Wait until another thread has panicked. For one waiter
pub async fn wait() {
    WAKE.notified().await;
}

/// The report about it
pub fn news() -> Option<String> {
    crate::shell::lock(&NEWS).take()
}

/// None: somebody has it, maybe this very thread
fn try_lock<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The report

/// Write it down. The file as it is shown
fn report(panic: &PanicHookInfo, terminal: &str) -> io::Result<String> {
    let home = Home::from_env().ok_or(io::ErrorKind::NotFound)?;
    let now = SystemTime::now();
    let system = rustix::system::uname();
    let text = format!(
        "Read this before you send it to anybody: the message can quote a piece of your files or of the conversation.\n\
         \n\
         capy {}\n\
         System: {} {}, {}\n\
         Terminal: {terminal}\n\
         Time: {} UTC\n\
         In the thread: {}\n\
         \n\
         {panic}\n\
         \n\
         {}\n",
        crate::proto::VERSION,
        system.sysname().to_string_lossy(),
        system.release().to_string_lossy(),
        std::env::consts::ARCH,
        stamp(now),
        std::thread::current().name().unwrap_or("without a name"),
        // Whatever RUST_BACKTRACE says
        Backtrace::force_capture(),
    );
    let file = write(&home, now, &text)?;
    Ok(tilde(&file, home_dir().as_deref()))
}

fn write(home: &Home, now: SystemTime, text: &str) -> io::Result<PathBuf> {
    let dir = home.logs_dir();
    home.ensure_private_dir(&dir)?;
    let stamp = stamp(now);
    let mut result = Err(io::ErrorKind::AlreadyExists.into());
    for number in 1..=PER_SECOND {
        let number = match number {
            1 => String::new(),
            more => format!("-{more}"),
        };
        let path = dir.join(format!("crash-{stamp}{number}.txt"));
        match paths::create_new_private(&path) {
            Ok(mut file) => {
                file.write_all(text.as_bytes())?;
                result = Ok(path);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    let _ = keep_newest(&dir);
    result
}

/// The reports in this folder, the newest last
pub fn reports(dir: &Path) -> Vec<PathBuf> {
    let files = fs::read_dir(dir).into_iter().flatten();
    let mut reports: Vec<PathBuf> = files
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with("crash-") && name.ends_with(".txt")
        })
        .collect();
    // By the time in the name. Without the ending, or …-2.txt would come before ….txt
    reports.sort_by_cached_key(|path| path.with_extension(""));
    reports
}

fn keep_newest(dir: &Path) -> io::Result<()> {
    let reports = reports(dir);
    let old = reports.len().saturating_sub(KEPT);
    for path in &reports[..old] {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// `20261229-211530`, in UTC
fn stamp(time: SystemTime) -> String {
    let since = time.duration_since(SystemTime::UNIX_EPOCH);
    let seconds = since.unwrap_or_default().as_secs();
    let (mut days, seconds) = (seconds / 86_400, seconds % 86_400);
    let is_leap = |year: u64| {
        year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
    };
    let mut year = 1970;
    while days >= 365 + u64::from(is_leap(year)) {
        days -= 365 + u64::from(is_leap(year));
        year += 1;
    }
    let february = 28 + u64::from(is_leap(year));
    let mut month = 1;
    for length in [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30] {
        if days < length {
            break;
        }
        days -= length;
        month += 1;
    }
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    format!(
        "{year}{month:02}{:02}-{hour:02}{minute:02}{second:02}",
        days + 1
    )
}

/// The only variables that are looked at, once at the start: they say which terminal this is
pub fn terminal() -> String {
    let known = ["TERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION"]
        .map(|name| std::env::var(name).unwrap_or_default());
    let known = known.iter().filter(|value| !value.is_empty());
    let known: Vec<String> = known
        .map(|value| value.escape_debug().to_string())
        .collect();
    known.join(" ")
}

// ---------------------------------------------------------------------------------------------------------------
// For tests

/// Where a test wants a panic, at F12 (docs/testing.md)
const ENV_TEST: &str = "CAPY_TEST_PANIC";

/// None without a scripted model, whatever the variable says
pub fn wanted_by_test() -> Option<String> {
    std::env::var_os(scripted::ENV)?;
    std::env::var(ENV_TEST).ok()
}

pub fn test(place: &str, terminal: &mut screen::Terminal, runtime: &tokio::runtime::Runtime) {
    /// Panics when it is cleaned up
    struct Again;
    impl Drop for Again {
        fn drop(&mut self) {
            panic!("a test, again");
        }
    }
    match place {
        "loop" => panic!("a test"),
        "task" => drop(runtime.spawn(async { panic!("a test") })),
        "draw" | "twice" => {
            let _again = (place == "twice").then(|| Again);
            let _ = super::draw(terminal, |_| panic!("a test"));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    #[test]
    fn times() {
        assert_eq!(stamp(at(0)), "19700101-000000");
        // Leap years, and one that would be if it weren't for the century
        assert_eq!(stamp(at(951_782_400)), "20000229-000000");
        assert_eq!(stamp(at(1_709_251_199)), "20240229-235959");
        assert_eq!(stamp(at(1_735_689_599)), "20241231-235959");
        assert_eq!(stamp(at(4_107_542_400)), "21000301-000000");
        assert_eq!(stamp(at(1_798_578_930)), "20261229-211530");
    }

    #[test]
    fn the_newest_reports_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path().join("h"));
        let names = || {
            let files = fs::read_dir(home.logs_dir()).unwrap();
            let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
            let mut names: Vec<String> = names.collect();
            names.sort();
            names
        };
        // More in one second than are taken
        for _ in 0..PER_SECOND {
            write(&home, at(60), "one").unwrap();
        }
        assert!(write(&home, at(60), "one").is_err());
        assert_eq!(names().len(), PER_SECOND);
        fs::write(home.daemon_log(), "").unwrap();
        for second in 61..70 {
            write(&home, at(second), "one").unwrap();
        }
        let mut kept: Vec<String> = (61..70)
            .map(|second| format!("crash-19700101-0001{:02}.txt", second - 60))
            .collect();
        kept.insert(0, "crash-19700101-000100-5.txt".into());
        kept.push("daemon.log".into());
        assert_eq!(names(), kept);
    }

    #[test]
    fn the_message() {
        let file = "~/.capy/logs/crash-20261229-211530.txt";
        assert_eq!(
            message(file, Some("capy -r 01a2c1f41a8a")),
            "capy crashed. This is a mistake in capy. Your thread is saved.\n\
             What happened:             ~/.capy/logs/crash-20261229-211530.txt\n\
             To continue this thread:   capy -r 01a2c1f41a8a\n"
        );
        assert_eq!(
            message(file, None),
            "capy crashed. This is a mistake in capy.\n\
             What happened:             ~/.capy/logs/crash-20261229-211530.txt\n"
        );
    }
}
