//! One shell command: `bash -c`, everything it starts, and what it prints.
//!
//! The command is the leader of a process group of its own, and stopping it kills the whole group, so
//! `ffmpeg … | tail` or `make; echo done` leaves nothing running. What it prints on stdout and stderr goes through one
//! pipe, in the order it was printed, into a [`Output`] that can be read at any time.
//!
//! It is over when bash has exited and nothing holds the pipe any more: `server &` counts as running for as long as
//! the server does, but `nohup server > log &` leaves it to itself.
//!
//! The group is only ever killed while bash hasn't been waited for. Until then the kernel gives its pid, which is the
//! group's id, to nobody else, so a kill can't hit a stranger.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::Duration;

use anyhow::Context as _;
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe;
use tokio::process::{Child, Command};
use tokio::sync::watch;

/// How much of the output is kept in memory: enough for the 30,000 characters a tool result may have
const TAIL_BYTES: usize = 128 * 1024;
/// After the group was killed, how long a process that left the group may still hold the pipe
const LAST_OUTPUT: Duration = Duration::from_millis(500);
/// The log of a background task gets no longer than this. Then its older half goes
const MAX_LOG: u64 = 10 * 1024 * 1024;

/// How a command ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal,
}

/// A running (or finished) command. Dropping the last handle stops it
pub struct Shell {
    /// Until it has been waited for
    child: Mutex<Option<Child>>,
    output: Mutex<Output>,
    stopped: watch::Sender<bool>,
}

/// The reading end of the command's output, for [`Shell::run`]
pub struct Pipe(pipe::Receiver);

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shell {
    /// Start the command in `dir`. Somebody has to [`run`](Self::run) it, or it blocks when the pipe is full
    pub fn spawn(command: &str, dir: &Path) -> anyhow::Result<(Arc<Self>, Pipe)> {
        // macOS can't make a pipe that is close-on-exec from the start. Another command started in that moment would
        // hold this one's pipe open for as long as it runs
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let guard = lock(&ONE_AT_A_TIME);
        let (reader, writer) = std::io::pipe().context("could not start bash")?;
        let mut bash = Command::new("bash");
        bash.current_dir(dir)
            .arg("-c")
            .arg(command)
            .stdin(Stdio::null())
            .stdout(writer.try_clone().context("could not start bash")?)
            .stderr(writer)
            .process_group(0);
        let child = bash.spawn().context("could not start bash")?;
        // The command still has our copies of the writing end
        drop(bash);
        drop(guard);
        let shell = Arc::new(Self {
            child: Mutex::new(Some(child)),
            output: Mutex::new(Output::default()),
            stopped: watch::Sender::new(false),
        });
        let reader = pipe::Receiver::from_owned_fd(OwnedFd::from(reader))
            .context("could not read what bash prints")?;
        Ok((shell, Pipe(reader)))
    }

    /// Take in the output until the command is over
    pub async fn run(&self, pipe: Pipe) -> Exit {
        let mut stopped = self.stopped.subscribe();
        let given_up = async {
            let _ = stopped.wait_for(|stopped| *stopped).await;
            tokio::time::sleep(LAST_OUTPUT).await;
        };
        tokio::select! {
            () = self.read(pipe) => {}
            () = given_up => {}
        }
        self.wait().await
    }

    async fn read(&self, Pipe(mut pipe): Pipe) {
        let mut buffer = vec![0; 16 * 1024];
        while let Ok(n @ 1..) = pipe.read(&mut buffer).await {
            self.output().push(&buffer[..n]);
        }
    }

    /// Wait for bash. Polled under the lock, so that nobody kills the group once its id is free
    async fn wait(&self) -> Exit {
        poll_fn(|cx| {
            let mut child = lock(&self.child);
            let Some(running) = child.as_mut() else {
                return Poll::Ready(Exit::Signal);
            };
            // The child itself remembers who waits for it, so a new future for every poll is fine
            let Poll::Ready(status) = pin!(running.wait()).as_mut().poll(cx) else {
                return Poll::Pending;
            };
            *child = None;
            let code = status.ok().and_then(|status| status.code());
            Poll::Ready(code.map_or(Exit::Signal, Exit::Code))
        })
        .await
    }

    /// Kill the whole group. False, and nothing happens, when the command is over
    pub fn stop(&self) -> bool {
        let child = lock(&self.child);
        if let Some(child) = &*child {
            kill_group(child);
        }
        self.stopped.send_replace(true);
        child.is_some()
    }

    pub fn output(&self) -> MutexGuard<'_, Output> {
        lock(&self.output)
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        // tokio waits for the child then
        self.stop();
    }
}

fn kill_group(child: &Child) {
    let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
    if let Some(pid) = pid.and_then(Pid::from_raw) {
        // Fails when all of it has exited already
        let _ = kill_process_group(pid, Signal::KILL);
    }
}

/// What a command has printed: the end in memory, and more of it in a file once it is a background task
#[derive(Default)]
pub struct Output {
    tail: VecDeque<u8>,
    /// All of it, also what isn't kept
    chars: u64,
    log: Option<Log>,
}

impl Output {
    fn push(&mut self, bytes: &[u8]) {
        self.chars += count_chars(bytes);
        self.tail.extend(bytes);
        let over = self.tail.len().saturating_sub(TAIL_BYTES);
        self.tail.drain(..over);
        if let Some(log) = &mut self.log
            && let Err(e) = log.push(bytes)
        {
            tracing::warn!("couldn't write a task's log: {e}");
            self.log = None;
        }
    }

    /// The last `max` characters, with a note about what is missing before them
    pub fn text(&self, max: usize) -> String {
        let bytes: Vec<u8> = self.tail.iter().copied().collect();
        keep_tail(&bytes, self.chars, max)
    }

    /// Write everything from now on to `path` too, starting with what is in memory
    pub fn log_to(&mut self, path: PathBuf) -> std::io::Result<()> {
        let mut log = Log::create(path)?;
        let (first, second) = self.tail.as_slices();
        log.push(first)?;
        log.push(second)?;
        self.log = Some(log);
        Ok(())
    }
}

/// UTF-8 characters that begin in these bytes
fn count_chars(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|&&b| b & 0xC0 != 0x80).count() as u64
}

/// The last `max` characters of `tail`, the end of an output of `total` characters
fn keep_tail(tail: &[u8], total: u64, max: usize) -> String {
    // It may begin in the middle of a character
    let start = if count_chars(tail) < total {
        tail.iter()
            .position(|b| b & 0xC0 != 0x80)
            .unwrap_or(tail.len())
    } else {
        0
    };
    let text = String::from_utf8_lossy(&tail[start..]);
    let have = text.chars().count();
    let kept: String = text.chars().skip(have.saturating_sub(max)).collect();
    match total.saturating_sub(have.min(max) as u64) {
        0 => kept,
        cut => format!("... ({cut} characters cut)\n{kept}"),
    }
}

/// The file with a background task's output
struct Log {
    file: std::fs::File,
    path: PathBuf,
    len: u64,
}

impl Log {
    fn create(path: PathBuf) -> std::io::Result<Self> {
        if let Some(dir) = path.parent() {
            crate::paths::create_private_dir_all(dir)?;
        }
        Ok(Self {
            file: crate::paths::create_new_append_private(&path)?,
            path,
            len: 0,
        })
    }

    fn push(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        if self.len + bytes.len() as u64 > MAX_LOG {
            let rest = read_end(&self.path, MAX_LOG / 2)?;
            self.file.set_len(0)?;
            self.file.write_all(b"... (earlier output cut)\n")?;
            self.file.write_all(&rest)?;
            self.len = self.file.metadata()?.len();
        }
        self.file.write_all(bytes)?;
        self.len += bytes.len() as u64;
        Ok(())
    }
}

/// The last `max` bytes of a file
fn read_end(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(max)))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The end of a task's log, as [`Output::text`] would say it
pub fn read_log(path: &Path, max: usize) -> std::io::Result<String> {
    let len = std::fs::metadata(path)?.len();
    let bytes = read_end(path, TAIL_BYTES as u64)?;
    // Characters before the part that was read aren't counted, only that there are some
    let before = len.saturating_sub(bytes.len() as u64);
    Ok(keep_tail(&bytes, count_chars(&bytes) + before, max))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Whether a process with this command line exists (`marker` makes it unique)
    pub fn is_running(marker: &str) -> bool {
        let output = std::process::Command::new("ps")
            .args(["-axo", "stat=,command="])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.contains(marker) && !line.trim_start().starts_with('Z'))
    }

    /// Wait until it is so. Processes that were killed take a moment to go
    pub fn eventually(what: &str, done: impl Fn() -> bool) {
        let start = std::time::Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A sleep nobody else has: its length names it
    pub fn long_sleep() -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        format!("sleep 9{:07}.{n:04}", std::process::id())
    }

    fn start(command: &str) -> (Arc<Shell>, tokio::task::JoinHandle<Exit>) {
        let (shell, pipe) = Shell::spawn(command, Path::new(".")).unwrap();
        let running = shell.clone();
        (shell, tokio::spawn(async move { running.run(pipe).await }))
    }

    #[tokio::test]
    async fn output_and_exit_codes() {
        let (shell, run) = start("echo hi; echo oops >&2; echo bye; exit 3");
        assert_eq!(run.await.unwrap(), Exit::Code(3));
        // In the order it was printed
        assert_eq!(shell.output().text(100), "hi\noops\nbye\n");
        let (_, run) = start("kill -9 $$");
        assert_eq!(run.await.unwrap(), Exit::Signal);
        // Closing stdout isn't the end
        let (shell, run) = start("exec >/dev/null 2>&1; sleep 0.2; exit 4");
        assert_eq!(run.await.unwrap(), Exit::Code(4));
        assert_eq!(shell.output().text(100), "");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopping_reaches_everything_the_command_started() {
        for shape in ["SLEEP | cat", "SLEEP; echo ok", "SLEEP & wait", "(SLEEP &)"] {
            let sleep = long_sleep();
            let (shell, run) = start(&format!("echo go; {}", shape.replace("SLEEP", &sleep)));
            eventually("it runs", || is_running(&sleep));
            eventually("it printed", || shell.output().text(10).contains("go"));
            shell.stop();
            run.await.unwrap();
            eventually(shape, || !is_running(&sleep));
            assert_eq!(shell.output().text(10), "go\n");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropping_it_stops_it_and_a_daemon_is_left_alone() {
        let sleep = long_sleep();
        let (shell, run) = start(&format!("{sleep}; true"));
        eventually("it runs", || is_running(&sleep));
        run.abort();
        let _ = run.await;
        drop(shell);
        eventually("it is gone", || !is_running(&sleep));

        // One that let go of the pipe isn't waited for, and stopping afterwards doesn't touch it
        let sleep = long_sleep();
        let (shell, run) = start(&format!("nohup {sleep} >/dev/null 2>&1 & echo started"));
        assert_eq!(run.await.unwrap(), Exit::Code(0));
        shell.stop();
        drop(shell);
        assert!(is_running(&sleep));
        let _ = std::process::Command::new("pkill")
            .args(["-f", &sleep])
            .status();
    }

    #[test]
    fn keeps_the_end() {
        assert_eq!(keep_tail(b"abcdef", 6, 3), "... (3 characters cut)\ndef");
        assert_eq!(keep_tail(b"abc", 3, 3), "abc");
        // The buffer begins in the middle of an é
        assert_eq!(keep_tail(b"\xa9ab", 9, 5), "... (7 characters cut)\nab");
        let mut output = Output::default();
        for _ in 0..TAIL_BYTES {
            output.push("é".as_bytes());
        }
        assert_eq!(output.tail.len(), TAIL_BYTES);
        let cut = TAIL_BYTES - 2;
        assert_eq!(output.text(2), format!("... ({cut} characters cut)\néé"));
    }

    #[test]
    fn a_log_has_what_came_before_it_and_a_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks/1.log");
        let mut output = Output::default();
        output.push(b"before\n");
        output.log_to(path.clone()).unwrap();
        output.push(b"after\n");
        assert_eq!(read_log(&path, 100).unwrap(), "before\nafter\n");
        assert_eq!(read_log(&path, 3).unwrap(), "... (10 characters cut)\ner\n");
        let chunk = vec![b'x'; 1024 * 1024];
        for _ in 0..25 {
            output.push(&chunk);
        }
        output.push(b"the end");
        assert!(std::fs::metadata(&path).unwrap().len() <= MAX_LOG);
        assert!(std::fs::read(&path).unwrap().starts_with(b"... (earlier"));
        assert!(read_log(&path, 10).unwrap().ends_with("xxxthe end"));
    }
}
