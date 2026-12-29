//! One shell command: `bash -c`, everything it starts, and what it prints.
//!
//! The command is the leader of a process group of its own, and stopping it kills the whole group, so
//! `ffmpeg … | tail` or `make; echo done` leaves nothing running. What it prints on stdout and stderr goes through one
//! pipe, in the order it was printed, into a [`Output`] that can be read at any time.
//!
//! It is over when bash has exited and nothing holds the pipe any more: `server &` counts as running for as long as
//! the server does, but `nohup server > log &` leaves it to itself.
//!
//! A background task is asked to stop first ([`Shell::stop_gently`]), so that a conversion can finish its file, and
//! killed when it doesn't. What is killed gets a second signal once bash has exited ([`group`]). A command that ends by
//! itself gets none: what it left in the background stays.
//!
//! The group only ever gets a signal while bash hasn't been waited for. Until then the kernel gives its pid, which is
//! the group's id, to nobody else, so a signal can't hit a stranger.
//!
//! A command that wants to ask something on the terminal (`sudo`, `ssh`) would wait for ever: the terminal is capy's, so
//! the kernel suspends whoever else reads from it. That is noticed, and ends the command. In a background process there
//! is no terminal, and such commands fail by themselves.
//!
//! `cargo test | tail` ends with the exit code of `tail`. Bash knows the others too, and says them when it exits
//! ([`Statuses`]).

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io::{PipeReader, Read as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::Poll;
use std::time::Duration;

use anyhow::Context as _;
use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, kill_process_group, test_kill_process_group, waitid,
};
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe;
use tokio::process::Child;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

use crate::sandbox::{Plan, hooks, notes};
use crate::{group, tools};

/// How much of the output is kept in memory: enough for the 30,000 characters a tool result may have
const TAIL_BYTES: usize = 128 * 1024;
/// After the group was killed, how long a process that left the group may still hold the pipe
const LAST_OUTPUT: Duration = Duration::from_millis(500);
/// Bytes of what the sandbox's own program printed
const MAX_TROUBLE: u64 = 4096;
/// How long a command that was asked to stop may take
pub const GENTLE: Duration = Duration::from_secs(2);
/// How often to look whether it is gone
const LOOK: Duration = Duration::from_millis(20);
/// The log of a background task gets no longer than this. Then its older half goes
const MAX_LOG: u64 = 10 * 1024 * 1024;

/// How a command ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal,
    /// It wanted to use the terminal, and was stopped
    Terminal,
}

/// A running (or finished) command. Dropping the last handle stops it
pub struct Shell {
    /// Until it has been waited for
    child: Mutex<Option<Child>>,
    output: Mutex<Output>,
    stop: watch::Sender<Stop>,
    script: Script,
    hooks: hooks::Watch,
    /// What the sandbox's own program printed: why it couldn't start bash
    trouble: Mutex<Option<PipeReader>>,
    /// If the command ends with a pipe
    statuses: Mutex<Option<Statuses>>,
}

/// The statuses of the last pipe in a command, from bash itself. They come through a pipe of their own, so nothing of it is in
/// the output
struct Statuses {
    pipe: tools::Pipe,
    from: PipeReader,
    /// Once they are read
    said: String,
}

/// Commands use low numbers for files of their own, and bash itself those from 10 on
const FIRST_FD: i32 = 90;
/// Bytes of the statuses that are read
const MAX_STATUSES: u64 = 4096;

impl Statuses {
    /// What bash runs, and where it writes. None: nobody asks, and the command runs as it is
    fn ask(command: &str) -> Option<(Self, String, OwnedFd)> {
        let pipe = tools::Pipe::of(command)?;
        let (from, to) = std::io::pipe().ok()?;
        let to = rustix::io::fcntl_dupfd_cloexec(to, FIRST_FD).ok()?;
        let n = to.as_raw_fd();
        // On the first line of the command, so that the lines in bash's messages keep their numbers. The braces keep it out
        // of what `set -x` prints. With a trap, the bash of macOS catches SIGPIPE, and `echo "$x" | head -1` prints an error.
        // The two for PIPE give it back what it had before
        let command = format!(
            "trap : PIPE; trap '{{ builtin echo \"${{PIPESTATUS[@]}}\" >&{n}; }} 2>/dev/null' EXIT; trap - PIPE; {command}"
        );
        let said = String::new();
        Some((Self { pipe, from, said }, command, to))
    }

    /// Bash has exited. What it left running may have the pipe too, so this takes only what is there
    fn read(&mut self) {
        let _ = rustix::io::ioctl_fionbio(&self.from, true);
        let mut said = Vec::new();
        let _ = (&self.from).take(MAX_STATUSES).read_to_end(&mut said);
        // A part of the pipe that bash itself runs may say something before the end
        let said = String::from_utf8_lossy(&said);
        self.said = said.lines().last().unwrap_or_default().to_string();
    }
}

/// Let the new process have this under the number it has here. Only that one: other programs that start now don't get it
fn pass_on(bash: &mut tokio::process::Command, fd: OwnedFd) {
    // SAFETY: one system call between fork and exec
    unsafe {
        bash.pre_exec(move || {
            rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::empty())?;
            Ok(())
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
enum Stop {
    No,
    /// It got SIGTERM
    Asked,
    Killed,
}

/// The commands of this process, also some that are over
static ALL: Mutex<Vec<Weak<Shell>>> = Mutex::new(Vec::new());

/// Kill them all, and start no other: for a process that exits without taking its time
pub fn stop_all() {
    let all = lock(&ALL);
    let shells: Vec<_> = all.iter().filter_map(Weak::upgrade).collect();
    for shell in &shells {
        shell.stop();
    }
    // Nobody else waits for them while these are locked
    let children: Vec<_> = shells.iter().map(|shell| lock(&shell.child)).collect();
    let groups = children.iter().filter_map(|child| leader(child.as_ref()?));
    group::kill_rest_within(&groups.collect::<Vec<_>>(), group::REST);
    drop(children);
    // It stays locked. A turn that still goes on would start its next command
    std::mem::forget(all);
}

/// The reading end of the command's output, for [`Shell::run`]
pub struct Pipe(pipe::Receiver);

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A command, and what it can reach
#[derive(Debug, Clone)]
pub struct Script {
    pub text: String,
    pub plan: Plan,
}

/// With everything open
impl From<&String> for Script {
    fn from(text: &String) -> Self {
        text.as_str().into()
    }
}

impl From<&str> for Script {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_string(),
            plan: Plan::none(),
        }
    }
}

impl Shell {
    /// Start the command in `dir`. Somebody has to [`run`](Self::run) it, or it blocks when the pipe is full
    pub fn spawn(command: impl Into<Script>, dir: &Path) -> anyhow::Result<(Arc<Self>, Pipe)> {
        let mut command = command.into();
        command.plan.prepare();
        let hooks = hooks::Watch::new(&command.plan);
        // Until the command is in the list: stop_all has to find it, or keep it from starting
        let mut all = lock(&ALL);
        let started = crate::start::alone(|| -> anyhow::Result<_> {
            let (reader, writer) = std::io::pipe()?;
            let (statuses, text, to) = match Statuses::ask(&command.text) {
                Some((statuses, text, to)) => (Some(statuses), Some(text), Some(to)),
                None => (None, None, None),
            };
            let text = text.as_ref().unwrap_or(&command.text);
            let (mut bash, trouble) = command.plan.bash_into(text, writer)?;
            if let Some(to) = to {
                pass_on(&mut bash, to);
            }
            bash.current_dir(dir).stdin(Stdio::null());
            if !command.plan.is_session() {
                bash.process_group(0);
            }
            // Our copies of the writing end go with `bash`
            Ok((bash.spawn()?, reader, statuses, trouble))
        });
        let (child, reader, statuses, trouble) = started.context("could not start bash")?;
        let shell = Arc::new(Self {
            child: Mutex::new(Some(child)),
            output: Mutex::new(Output::default()),
            stop: watch::Sender::new(Stop::No),
            script: command,
            hooks,
            trouble: Mutex::new(trouble),
            statuses: Mutex::new(statuses),
        });
        all.retain(|other| other.strong_count() > 0);
        all.push(Arc::downgrade(&shell));
        drop(all);
        let reader = pipe::Receiver::from_owned_fd(OwnedFd::from(reader))
            .context("could not read what bash prints")?;
        Ok((shell, Pipe(reader)))
    }

    /// What capy has to say about the pipe and the sandbox once the command is over, each a line
    pub fn notes(&self, output: &str, exit: Exit) -> Vec<String> {
        let Script { text, plan } = &self.script;
        let mut lines = notes::about(plan, text, output, exit != Exit::Code(0));
        lines.extend(notes::changed(&self.hooks));
        let statuses = lock(&self.statuses);
        let failed = statuses.as_ref().and_then(|s| s.pipe.failed(&s.said));
        // Any other exit code says by itself that something went wrong
        if let Some((what, code)) = failed.filter(|_| exit == Exit::Code(0)) {
            lines.push(notes::failed_in_pipe(what, code));
        }
        lines
    }

    /// Take in the output until the command is over
    pub async fn run(&self, pipe: Pipe) -> Exit {
        let mut over = pin!(self.over(pipe));
        tokio::select! {
            biased;
            exit = &mut over => return exit,
            () = self.wants_terminal() => {}
        }
        self.stop();
        over.await;
        Exit::Terminal
    }

    async fn over(&self, pipe: Pipe) -> Exit {
        let mut stop = self.stop.subscribe();
        let given_up = async {
            let _ = stop.wait_for(|stop| *stop == Stop::Killed).await;
            tokio::time::sleep(LAST_OUTPUT).await;
        };
        tokio::select! {
            () = self.read(pipe) => {}
            () = given_up => {}
        }
        let exit = self.wait().await;
        if let Some(trouble) = lock(&self.trouble).take() {
            // Only what is there: the program may stay longer than the command
            let _ = rustix::io::ioctl_fionbio(&trouble, true);
            let mut said = Vec::new();
            let _ = trouble.take(MAX_TROUBLE).read_to_end(&mut said);
            self.output().push(&said);
        }
        if let Some(statuses) = lock(&self.statuses).as_mut() {
            statuses.read();
        }
        exit
    }

    /// Resolves when the kernel has suspended the command because it used the terminal. All of its group gets that
    /// signal, so looking at bash is enough
    async fn wants_terminal(&self) {
        // Also comes when a child is suspended
        let Ok(mut children) = signal(SignalKind::child()) else {
            return std::future::pending().await;
        };
        loop {
            if self.is_kept_from_terminal() {
                return;
            }
            if children.recv().await.is_none() {
                return std::future::pending().await;
            }
        }
    }

    fn is_kept_from_terminal(&self) -> bool {
        let child = lock(&self.child);
        let Some(pid) = child.as_ref().and_then(leader) else {
            return false;
        };
        let look = WaitIdOptions::STOPPED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
        let status = waitid(WaitId::Pid(pid), look).ok().flatten();
        let by = status.and_then(|status| status.stopping_signal());
        by.is_some_and(|by| {
            [Signal::TTIN, Signal::TTOU]
                .map(Signal::as_raw)
                .contains(&by)
        })
    }

    async fn read(&self, Pipe(mut pipe): Pipe) {
        let mut buffer = vec![0; 16 * 1024];
        while let Ok(n @ 1..) = pipe.read(&mut buffer).await {
            self.output().push(&buffer[..n]);
        }
    }

    /// Wait for bash, and for all the others too when they were asked to stop: some may still be finishing a file
    async fn wait(&self) -> Exit {
        let mut stop = self.stop.subscribe();
        loop {
            stop.mark_unchanged();
            tokio::select! {
                biased;
                exit = self.reap() => match exit {
                    Some(exit) => return exit,
                    None => tokio::time::sleep(LOOK).await,
                },
                _ = stop.changed() => {}
            }
        }
    }

    /// Polled under the lock, so that nobody sends the group a signal once its id is free. None: not yet, some of it
    /// is still stopping, or bash itself after it was killed
    async fn reap(&self) -> Option<Exit> {
        poll_fn(|cx| {
            let mut child = lock(&self.child);
            let Some(running) = child.as_mut() else {
                return Poll::Ready(Some(Exit::Signal));
            };
            let stop = *self.stop.borrow();
            match leader(running) {
                Some(group) if stop == Stop::Asked && is_alive(group) => return Poll::Ready(None),
                Some(group) if stop == Stop::Killed => match group::has_exited(group) {
                    // Not `wait` below: it would free the id as soon as bash exits
                    Ok(false) => return Poll::Ready(None),
                    Ok(true) => group::kill(group),
                    Err(_) => {}
                },
                _ => {}
            }
            // The child itself remembers who waits for it, so a new future for every poll is fine
            let Poll::Ready(status) = pin!(running.wait()).as_mut().poll(cx) else {
                return Poll::Pending;
            };
            *child = None;
            let code = status.ok().and_then(|status| status.code());
            Poll::Ready(Some(code.map_or(Exit::Signal, Exit::Code)))
        })
        .await
    }

    /// Kill the whole group. False, and nothing happens, when the command is over
    pub fn stop(&self) -> bool {
        let child = lock(&self.child);
        send(child.as_ref(), Signal::KILL);
        self.stop.send_replace(Stop::Killed);
        child.is_some()
    }

    /// Ask the whole group to stop, and kill it if it doesn't. False, and nothing happens, when the command is over.
    /// Inside a runtime only
    pub fn stop_gently(self: &Arc<Self>) -> bool {
        let child = lock(&self.child);
        if *self.stop.borrow() == Stop::No && child.is_some() {
            send(child.as_ref(), Signal::TERM);
            self.stop.send_replace(Stop::Asked);
            let shell = Arc::downgrade(self);
            tokio::spawn(async move {
                tokio::time::sleep(GENTLE).await;
                if let Some(shell) = shell.upgrade() {
                    shell.stop();
                }
            });
        }
        child.is_some()
    }

    pub fn output(&self) -> MutexGuard<'_, Output> {
        lock(&self.output)
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.stop();
        let Some(child) = lock(&self.child).take() else {
            return;
        };
        // Whoever drops it can't wait. If there is no thread for it, tokio still waits for the child
        let rest = move || {
            if let Some(group) = leader(&child) {
                group::kill_rest(group);
            }
        };
        let _ = std::thread::Builder::new()
            .name("stopped".into())
            .spawn(rest);
    }
}

/// The command's bash, whose id is that of the group too. None: it has been waited for
fn leader(child: &Child) -> Option<Pid> {
    group::of(child.id()?)
}

fn send(child: Option<&Child>, signal: Signal) {
    if let Some(group) = child.and_then(leader) {
        // Fails when all of it has exited already
        let _ = kill_process_group(group, signal);
    }
}

/// Whether anything in the group still runs. Its bash counts for nothing once it has exited, although it hasn't been
/// waited for
fn is_alive(group: Pid) -> bool {
    if !cfg!(target_os = "linux") {
        return test_kill_process_group(group).is_ok();
    }
    // Linux accepts signals for exited processes too
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    processes.flatten().any(|process| {
        let stat = std::fs::read_to_string(process.path().join("stat"));
        stat.is_ok_and(|stat| runs_in(&stat, group))
    })
}

/// Whether /proc/PID/stat is of a process in this group that hasn't exited: `PID (NAME) STATE PARENT GROUP …`
fn runs_in(stat: &str, group: Pid) -> bool {
    // The name may have spaces and parentheses
    let Some((_, rest)) = stat.rsplit_once(") ") else {
        return false;
    };
    let mut fields = rest.split(' ');
    let state = fields.next();
    let its_group = fields.nth(1).and_then(|id| id.parse().ok());
    its_group == Some(group.as_raw_nonzero().get()) && !matches!(state, Some("Z" | "X"))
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

    /// Add a line of capy's own
    pub fn note(&mut self, text: &str) {
        let broken = self.tail.back().is_some_and(|&last| last != b'\n');
        self.push(format!("{}{text}\n", if broken { "\n" } else { "" }).as_bytes());
    }

    /// The last `max` characters, with a note about what is missing before them
    pub fn text(&self, max: usize) -> String {
        let bytes: Vec<u8> = self.tail.iter().copied().collect();
        keep_tail(&bytes, self.chars, max)
    }

    /// How many characters it has printed in all
    pub fn chars(&self) -> u64 {
        self.chars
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

/// The last `max` characters of a text that somebody else may have cut already, and said so in up to `more` characters
pub fn end_of(text: &str, max: usize, more: usize) -> String {
    let chars = count_chars(text.as_bytes());
    match chars > (max + more) as u64 {
        true => keep_tail(text.as_bytes(), chars, max),
        false => text.to_string(),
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

    /// Whether a process has the marker in its command line, be it the bash that is to start the sleep. Not for
    /// checking that something runs: see [`is_asleep`]
    pub fn is_running(marker: &str) -> bool {
        any_command(|command| command.contains(marker))
    }

    /// Whether this [`long_sleep`] itself runs. It stays so until it ends. The bash or nohup before it can't be
    /// relied on: in the moment a process becomes another program, Linux shows it without a command line
    pub fn is_asleep(sleep: &str) -> bool {
        any_command(|command| command == sleep)
    }

    fn any_command(is_it: impl Fn(&str) -> bool) -> bool {
        let output = std::process::Command::new("ps")
            .args(["-axo", "stat=,command="])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.trim().split_once(' '))
            .any(|(state, command)| !state.starts_with('Z') && is_it(command.trim_start()))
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

    #[tokio::test]
    async fn a_part_of_a_pipe_that_failed_is_told() {
        let notes = async |command: &str| {
            let (shell, over) = start(command);
            let exit = over.await.unwrap();
            let output = shell.output().text(1000);
            (output.clone(), exit, shell.notes(&output, exit))
        };
        let hidden = "[capy: exit code 0, but (echo no; exit 101) in this pipe ended with 101]";
        assert_eq!(
            notes("(echo no; exit 101) 2>&1 | tail -5").await,
            ("no\n".into(), Exit::Code(0), vec![hidden.into()])
        );
        for command in [
            // The exit code says it already
            "(exit 3) | (exit 4)",
            "set -o pipefail; (exit 3) | cat",
            // It had enough, or this is its answer
            "yes | head -1",
            "grep nothing /dev/null | cat",
            // Another one came after it
            "(exit 3) | cat; true",
            "true | cat",
        ] {
            let (_, _, notes) = notes(command).await;
            assert_eq!(notes, [""; 0], "{command}");
        }
        // One that goes on in the background has the pipe too, and nobody waits for it
        let sleep = long_sleep();
        let command = format!("nohup {sleep} >/dev/null 2>&1 & (exit 3) | cat");
        let (_, _, notes) = notes(&command).await;
        assert_eq!(notes.len(), 1);
        let _ = std::process::Command::new("pkill")
            .args(["-f", &sleep])
            .status();
    }

    /// Nothing about a command is another way because of the line in front of it
    #[tokio::test]
    async fn asking_for_the_statuses_changes_nothing() {
        // These are left alone
        let others = [
            "echo a | cat \\",
            "echo a | cat\necho a | cat )",
            "f() {\n nosuch\n}\nf\necho a | cat",
            "cat <<X | cat\n$LINENO\nX",
            "echo() { printf no; }; false | true",
            "echo a | | cat",
            "trap 'echo b' EXIT; echo a | cat",
        ];
        assert!(
            others
                .iter()
                .all(|command| Statuses::ask(command).is_none())
        );
        let asked = [
            "echo $? $0 $LINENO $# \"$@\" $- | cat",
            "nosuch | cat\nnosuch | cat\necho $LINENO | cat",
            "echo a | cat # comment",
            "set -e; false; echo a | cat",
            "set -eu; echo $x | cat; echo b | cat",
            "set -x; echo a | cat",
            "echo a | exit 5",
            "exit 5; echo a | cat",
            "echo a | (exit 300)",
            "sleep 0 | kill -9 $$",
            "kill -TERM $$; echo a | cat",
            "exec 2>&1; nosuch | cat",
            "IFS=0; false | true",
            "x=$(seq 100000); echo \"$x\" | head -1",
            "readonly x=1; x=2; echo a | cat",
            "echo a | time cat 2>/dev/null",
            "ulimit -n 50; echo a | cat",
        ];
        for command in asked.into_iter().chain(others) {
            let (shell, over) = start(command);
            let exit = over.await.unwrap();
            let output = shell.output().text(10_000);
            let (mut child, reader) = crate::start::alone(|| {
                let (reader, writer) = std::io::pipe().unwrap();
                let mut bash = std::process::Command::new("bash");
                bash.args(["-c", command]).stdin(Stdio::null());
                bash.stdout(writer.try_clone().unwrap()).stderr(writer);
                (bash.spawn().unwrap(), reader)
            });
            let expected = std::io::read_to_string(reader).unwrap();
            let code = child.wait().unwrap().code();
            let code = code.map_or(Exit::Signal, Exit::Code);
            assert_eq!((output, exit), (expected, code), "{command}");
        }
        assert!(asked.iter().all(|command| Statuses::ask(command).is_some()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopping_reaches_everything_the_command_started() {
        for shape in ["SLEEP | cat", "SLEEP; echo ok", "SLEEP & wait", "(SLEEP &)"] {
            let sleep = long_sleep();
            let (shell, run) = start(&format!("echo go; {}", shape.replace("SLEEP", &sleep)));
            eventually("it runs", || is_asleep(&sleep));
            eventually("it printed", || shell.output().text(10).contains("go"));
            shell.stop();
            run.await.unwrap();
            eventually(shape, || !is_running(&sleep));
            assert_eq!(shell.output().text(10), "go\n");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_was_being_started_when_it_was_killed_assert_killed_too() {
        // Nobody waits for the command yet, so its group is still there. For one that is dropped there is no such test:
        // nothing can come in between its two signals
        let (shell, pipe) = Shell::spawn("sleep 1000; true", Path::new(".")).unwrap();
        let bash = leader(lock(&shell.child).as_ref().unwrap()).unwrap();
        assert!(shell.stop());
        let late = group::tests::Late::join(bash);
        assert_eq!(shell.run(pipe).await, Exit::Signal);
        late.assert_killed();
        assert!(!shell.stop());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropping_it_stops_it_and_a_daemon_is_left_alone() {
        let sleep = long_sleep();
        let (shell, run) = start(&format!("{sleep}; true"));
        eventually("it runs", || is_asleep(&sleep));
        run.abort();
        let _ = run.await;
        drop(shell);
        eventually("it is gone", || !is_running(&sleep));

        // One that let go of the pipe isn't waited for, and stopping afterwards doesn't touch it
        let sleep = long_sleep();
        let (shell, run) = start(&format!("nohup {sleep} >/dev/null 2>&1 & echo started"));
        assert_eq!(run.await.unwrap(), Exit::Code(0));
        // bash may be over before nohup has become the sleep
        eventually("it runs on", || is_asleep(&sleep));
        shell.stop();
        drop(shell);
        assert!(is_asleep(&sleep));
        let _ = std::process::Command::new("pkill")
            .args(["-f", &sleep])
            .status();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_gentle_stop_lets_a_command_finish_and_kills_one_that_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let done = dir.path().join("done");
        // The one that cleans up isn't bash, and doesn't hold the pipe
        let cleans = format!(
            "bash -c 'trap \"sleep 0.3; echo ok > {}; exit\" TERM; echo go; exec >/dev/null 2>&1; \
             while :; do sleep 0.02; done'; echo never",
            done.display()
        );
        let (shell, run) = start(&cleans);
        eventually("it runs", || shell.output().text(10).contains("go"));
        let begin = std::time::Instant::now();
        assert!(shell.stop_gently() && shell.stop_gently());
        assert_eq!(run.await.unwrap(), Exit::Signal);
        assert!(begin.elapsed() < GENTLE);
        assert_eq!(std::fs::read_to_string(&done).unwrap(), "ok\n");
        assert_eq!(shell.output().text(10), "go\n");
        assert!(!shell.stop_gently());

        // Neither bash nor its child listens, and nothing holds the pipe
        let sleep = long_sleep();
        let deaf = format!("trap '' TERM; exec >/dev/null 2>&1; {sleep} & wait; {sleep}");
        let (shell, run) = start(&deaf);
        eventually("it runs", || is_asleep(&sleep));
        let begin = std::time::Instant::now();
        assert!(shell.stop_gently());
        run.await.unwrap();
        assert!(begin.elapsed() >= GENTLE);
        eventually("it is gone", || !is_running(&sleep));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_that_asks_on_the_terminal_is_stopped() {
        // What the kernel sends to all of a group that reads from a terminal it may not use
        for signal in ["TTIN", "TTOU"] {
            let sleep = long_sleep();
            let (shell, run) = start(&format!(
                "{sleep} & echo Password:; kill -{signal} 0; echo no"
            ));
            let begin = std::time::Instant::now();
            assert_eq!(run.await.unwrap(), Exit::Terminal);
            assert!(begin.elapsed() < Duration::from_secs(10));
            assert_eq!(shell.output().text(20), "Password:\n");
            eventually("all of it is gone", || !is_running(&sleep));
        }
    }

    #[test]
    fn linux_says_what_runs_in_a_group() {
        let group = Pid::from_raw(42).unwrap();
        assert!(runs_in("43 (a) b (c) S 1 42 42 0 -1", group));
        assert!(!runs_in("42 (bash) Z 1 42 42 0 -1", group));
        assert!(!runs_in("43 (bash) S 42 41 42 0 -1", group));
        assert!(!runs_in("", group));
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
