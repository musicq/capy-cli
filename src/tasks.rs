//! The shell commands of one thread: the one the model waits for, and those that run in the background
//! (docs/design/background-tasks.md).
//!
//! [`Tasks::run`] runs a command and waits for it. When the user says something meanwhile ([`Tasks::set_steered`]),
//! it stops waiting and the command becomes a background task. Only who waits changes: the process and the task that
//! reads its output never notice. The waiting call itself decides that, so a command is over, timed out, cancelled or
//! moved, and never two of these. [`Tasks::start`] makes a command a background task from the start.
//!
//! Background tasks have a number, counted per thread, and at most [`MAX_RUNNING`] run at a time. Their output goes to
//! `threads/<id>/tasks/<number>.log` too. The session hears of every task that starts and ends through [`News`]; it
//! keeps the records and tells the model. A task lives as long as the session: dropping `News` stops them all.
//!
//! A sub-agent (subagent.rs) is a task too: it has a number from the same counter, and is listed, stopped and lost like
//! a command. It has no process and no log. Its work is kept here step by step, and is in its own journal.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::llm::Usage;
use crate::sandbox::notes;
use crate::shell::{self, Exit, Script, Shell, lock};
use crate::subagent::{self, AgentInfo, Ending, Limit, Step, Transcript};
use crate::thread::now_ms;

/// Commands that may run in the background at the same time in one thread
pub const MAX_RUNNING: usize = 4;
/// A command the user's message finds running gets this long from its start before it is moved: most are over by then
const GRACE: Duration = Duration::from_secs(1);
/// How much of a task's output goes into lists and messages about it
const TAIL_LINES: usize = 20;
const TAIL_CHARS: usize = 2000;
/// Finished tasks in a list, the latest ones
const LISTED: usize = 20;
/// The longest command text in lists
const COMMAND_CHARS: usize = 2000;
/// How long to wait for a stopped command: it may take its time to stop, and then half a second for its last output
///
/// Tests check what is recorded at the end, and a disk that many of them write to can take seconds for that
const STOPPING: Duration =
    shell::GENTLE.saturating_add(Duration::from_secs(if cfg!(test) { 30 } else { 1 }));

/// Why a command ended with [`Exit::Terminal`]
pub const ASKED: &str = "it asked for something on the terminal (a password or a confirmation?), where nobody can \
                         answer it";

/// A background task, for clients and in the journal
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskInfo {
    /// Counts from 1 in each thread
    pub id: u64,
    /// A sub-agent's title
    pub command: String,
    /// The tool call that started it
    pub call_id: String,
    pub state: TaskState,
    /// None while it runs, and when a signal ended it. A sub-agent has 0, or 1 when it failed, for clients that only
    /// know commands
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// With `state: stopped`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<StoppedBy>,
    /// Unix time
    pub started_ms: u64,
    /// So far, or in all. None when nobody knows
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// The last lines it printed
    #[serde(default)]
    pub tail: String,
    /// It is a sub-agent
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<Box<AgentInfo>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Running,
    /// By itself
    Finished,
    Stopped,
    /// capy crashed while it ran. It may have finished, died, or still be running
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoppedBy {
    User,
    Model,
    /// The time limit the model set
    Limit,
    /// capy went away without stopping it. Only of sub-agents, which can't go on without capy
    Crash,
    /// capy stopped (or was quit without a background process)
    #[serde(other)]
    Quit,
}

/// A task started or ended
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Started(TaskInfo),
    Ended(TaskInfo),
    /// A sub-agent does something else now, or used more. Not for the record
    Progress(TaskInfo),
    /// What a request of this sub-agent took
    Usage {
        agent: u64,
        /// `provider/id`
        model: String,
        usage: Usage,
        web_requests: u64,
    },
    /// With its report, or the last text it wrote
    AgentEnded(TaskInfo, String),
}

/// How the wait for a command ended
#[derive(Debug, PartialEq)]
pub enum Waited {
    Finished {
        exit: Exit,
        output: String,
        notes: Vec<String>,
    },
    TimedOut {
        output: String,
        notes: Vec<String>,
    },
    Moved {
        id: u64,
        output: String,
    },
}

/// The commands of a thread. A clone is another handle on the same ones
#[derive(Clone)]
pub struct Tasks(Arc<Inner>);

/// The session's end: what happens to the tasks. They are stopped when it is dropped
pub struct News {
    changes: mpsc::UnboundedReceiver<Change>,
    tasks: Tasks,
}

struct Inner {
    /// Where commands run
    dir: PathBuf,
    state: Mutex<State>,
    load: watch::Sender<Load>,
    changes: mpsc::UnboundedSender<Change>,
}

#[derive(Default)]
struct State {
    /// By id
    rows: Vec<Row>,
    last_id: u64,
    logs: Option<PathBuf>,
    /// The folder with a folder for each sub-agent
    agents: Option<PathBuf>,
    /// The last command that somebody waited for
    waited_for: Weak<Shell>,
}

/// What decides whether a command is moved
#[derive(Default, Clone, Copy, PartialEq)]
struct Load {
    /// The user said something that the model hasn't got yet
    steered: bool,
    /// Commands
    running: usize,
    agents: usize,
}

struct Row {
    /// As it was at the start, and complete once it ended
    info: TaskInfo,
    since: Instant,
    moved: bool,
    log: Option<PathBuf>,
    /// While it runs, and afterwards if there is no log to read
    shell: Option<Arc<Shell>>,
    stopped_by: Option<StoppedBy>,
    agent: Option<AgentRow>,
}

/// What a sub-agent has instead of a shell
struct AgentRow {
    /// Tells it to stop
    stop: Arc<Notify>,
    /// None: another process ran it. Its folder has them
    transcript: Option<Transcript>,
    dir: Option<PathBuf>,
    /// Once it ended
    report: String,
}

impl AgentRow {
    fn steps(&self) -> Vec<Step> {
        match (&self.transcript, &self.dir) {
            (Some(transcript), _) => transcript.steps.clone(),
            (None, Some(dir)) => subagent::read_transcript(dir).steps,
            (None, None) => Vec::new(),
        }
    }
}

impl Row {
    fn info(&self) -> TaskInfo {
        let mut info = self.info.clone();
        if info.state == TaskState::Running {
            info.elapsed_ms = Some(millis(self.since));
            if let Some(shell) = &self.shell {
                info.tail = tail(&shell.output().text(TAIL_CHARS));
            }
        }
        info
    }

    fn output(&self, max: usize) -> String {
        if let Some(agent) = &self.agent {
            let running = self.info.state == TaskState::Running;
            let text = match running || agent.report.is_empty() {
                true => subagent::steps_as_text(&subagent::last_steps(&agent.steps())),
                false => agent.report.clone(),
            };
            return match text.char_indices().nth(max) {
                Some((end, _)) => format!("{}\n[cut here]", &text[..end]),
                None => text,
            };
        }
        if let Some(shell) = &self.shell {
            return shell.output().text(max);
        }
        let log = self
            .log
            .as_ref()
            .and_then(|path| shell::read_log(path, max).ok());
        // The log may be gone, and a thread that isn't saved has none
        log.unwrap_or_else(|| self.info.tail.clone())
    }
}

fn millis(since: Instant) -> u64 {
    since.elapsed().as_millis() as u64
}

fn tail(output: &str) -> String {
    let lines: Vec<&str> = output.trim_end().lines().collect();
    lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n")
}

fn cut(command: &str) -> String {
    match command.char_indices().nth(COMMAND_CHARS) {
        Some((end, _)) => format!("{}…", &command[..end]),
        None => command.to_string(),
    }
}

/// A command somebody waits for. Dropped before [`Waiting::release`], it stops the command
struct Waiting(Option<Arc<Shell>>);

impl Waiting {
    fn release(mut self) {
        self.0 = None;
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(shell) = &self.0 {
            shell.stop();
        }
    }
}

impl Tasks {
    pub fn new(dir: impl Into<PathBuf>) -> (Self, News) {
        let (changes, news) = mpsc::unbounded_channel();
        let tasks = Self(Arc::new(Inner {
            dir: dir.into(),
            state: Mutex::default(),
            load: watch::Sender::default(),
            changes,
        }));
        let news = News {
            changes: news,
            tasks: tasks.clone(),
        };
        (tasks, news)
    }

    /// Run a command and wait for it, up to `limit`. With `can_move` it may become a background task instead.
    /// Dropping the future stops the command, unless it is a background task by then
    pub async fn run(
        &self,
        call_id: &str,
        command: impl Into<Script>,
        limit: Duration,
        can_move: bool,
        max_output: usize,
    ) -> anyhow::Result<Waited> {
        let since = Instant::now();
        let command = command.into();
        let (shell, mut over) = self.spawn(command.clone())?;
        self.state().waited_for = Arc::downgrade(&shell);
        let waiting = Waiting(Some(shell.clone()));
        let output = |shell: &Shell| shell.output().text(max_output);
        tokio::select! {
            biased;
            exit = &mut over => {
                let exit = exit.unwrap_or(Exit::Signal);
                let output = output(&shell);
                let notes = shell.notes(&output, exit);
                return Ok(Waited::Finished { exit, output: notes::unforged(output), notes });
            }
            () = self.time_to_move(since), if can_move => {}
            () = tokio::time::sleep_until(since + limit) => {
                shell.stop();
                let _ = over.await;
                let output = output(&shell);
                let notes = shell.notes(&output, Exit::Signal);
                return Ok(Waited::TimedOut { output: notes::unforged(output), notes });
            }
        }
        // Nothing here waits, so the call can't be cancelled between these
        let id = self.add(call_id, &command.text, since, true, &shell);
        waiting.release();
        self.state().waited_for = Weak::new();
        let output = notes::unforged(tail(&shell.output().text(TAIL_CHARS)));
        self.watch(id, over, None);
        Ok(Waited::Moved { id, output })
    }

    /// Start a command as a background task. Without a limit it runs until it ends or is stopped
    pub fn start(
        &self,
        call_id: &str,
        command: impl Into<Script>,
        limit: Option<Duration>,
    ) -> anyhow::Result<u64> {
        if self.0.load.borrow().running >= MAX_RUNNING {
            anyhow::bail!(
                "{MAX_RUNNING} background commands are running already, which is the most there can be. \
                 Stop one with `task`, or wait until one finishes"
            );
        }
        let command = command.into();
        let (shell, over) = self.spawn(command.clone())?;
        let id = self.add(call_id, &command.text, Instant::now(), false, &shell);
        self.watch(id, over, limit);
        Ok(id)
    }

    /// Whether the last command that somebody waited for is over. For after it was stopped: a second time changes nothing
    pub fn is_gone(&self) -> bool {
        let shell = self.state().waited_for.upgrade();
        shell.is_none_or(|shell| !shell.stop())
    }

    /// The command, and who reads what it prints
    fn spawn(&self, command: Script) -> anyhow::Result<(Arc<Shell>, JoinHandle<Exit>)> {
        let (shell, pipe) = Shell::spawn(command, &self.0.dir)?;
        let reader = shell.clone();
        let over = tokio::spawn(async move { reader.run(pipe).await });
        Ok((shell, over))
    }

    /// Resolves when the user said something, the command had its moment, and there is room for another task
    async fn time_to_move(&self, since: Instant) {
        let mut load = self.0.load.subscribe();
        loop {
            // The sender is in self
            let _ = load
                .wait_for(|load| load.steered && load.running < MAX_RUNNING)
                .await;
            if since.elapsed() >= GRACE {
                return;
            }
            tokio::time::sleep_until(since + GRACE).await;
        }
    }

    /// Make a running command a task
    fn add(
        &self,
        call_id: &str,
        command: &str,
        since: Instant,
        moved: bool,
        shell: &Arc<Shell>,
    ) -> u64 {
        let mut state = self.state();
        let id = state.new_id();
        let log = state.log_of(id);
        let log = log.filter(|path| {
            let made = shell.output().log_to(path.clone());
            if let Err(e) = &made {
                tracing::warn!("couldn't write {}: {e}", path.display());
            }
            made.is_ok()
        });
        let row = Row {
            info: TaskInfo {
                id,
                command: cut(command),
                call_id: call_id.to_string(),
                state: TaskState::Running,
                exit_code: None,
                stopped_by: None,
                started_ms: now_ms().saturating_sub(millis(since)),
                elapsed_ms: None,
                tail: String::new(),
                agent: None,
            },
            since,
            moved,
            log,
            shell: Some(shell.clone()),
            stopped_by: None,
            agent: None,
        };
        let _ = self.0.changes.send(Change::Started(row.info()));
        state.rows.push(row);
        self.0.load.send_modify(|load| load.running += 1);
        id
    }

    /// Give a sub-agent that is about to start its number. Returns it as it is at the start, its folder if the thread is
    /// saved, and what tells it to stop. [`Tasks::agent_ended`] has to follow
    pub fn add_agent(
        &self,
        call_id: &str,
        title: &str,
        agent: AgentInfo,
    ) -> (TaskInfo, Option<PathBuf>, Arc<Notify>) {
        let mut state = self.state();
        let id = state.new_id();
        let dir = state.agent_dir(id);
        let info = TaskInfo {
            id,
            command: title.to_string(),
            call_id: call_id.to_string(),
            state: TaskState::Running,
            exit_code: None,
            stopped_by: None,
            started_ms: now_ms(),
            elapsed_ms: None,
            tail: String::new(),
            agent: Some(Box::new(agent)),
        };
        let stop = Arc::new(Notify::new());
        state.rows.push(Row {
            info: info.clone(),
            since: Instant::now(),
            moved: false,
            log: None,
            shell: None,
            stopped_by: None,
            agent: Some(AgentRow {
                stop: stop.clone(),
                transcript: Some(Transcript::default()),
                dir: dir.clone(),
                report: String::new(),
            }),
        });
        self.0.load.send_modify(|load| load.agents += 1);
        (info, dir, stop)
    }

    /// Change what is known of a running sub-agent
    pub fn agent_changed(&self, id: u64, change: impl FnOnce(&mut AgentInfo, &mut Transcript)) {
        let mut state = self.state();
        let row = state.rows.iter_mut().find(|row| row.info.id == id);
        if let Some(row) = row
            && let Some(info) = &mut row.info.agent
            && let Some(transcript) = row.agent.as_mut().and_then(|a| a.transcript.as_mut())
        {
            change(info, transcript);
        }
    }

    /// Have the session tell clients how far it is
    pub fn agent_progress(&self, id: u64) {
        if let Some(info) = self.get(id) {
            let _ = self.0.changes.send(Change::Progress(info));
        }
    }

    pub fn agent_usage(&self, id: u64, model: String, usage: Usage, web_requests: u64) {
        self.agent_changed(id, |info, _| info.usage.add(usage));
        let _ = self.0.changes.send(Change::Usage {
            agent: id,
            model,
            usage,
            web_requests,
        });
    }

    pub fn agent_ended(&self, id: u64, ending: Ending) {
        let mut state = self.state();
        let Some(row) = state.rows.iter_mut().find(|row| row.info.id == id) else {
            return;
        };
        let mut info = row.info();
        info.state = match ending.stopped {
            true => TaskState::Stopped,
            false => TaskState::Finished,
        };
        info.stopped_by = (ending.stopped).then(|| row.stopped_by.unwrap_or(StoppedBy::Quit));
        info.exit_code = (!ending.stopped).then_some(i32::from(ending.error.is_some()));
        info.tail = short_tail(&ending.report);
        if let Some(agent) = &mut info.agent {
            agent.doing = None;
            agent.limit = ending.limit;
            agent.error = ending.error;
        }
        row.info = info.clone();
        if let Some(agent) = &mut row.agent {
            agent.report = ending.report.clone();
        }
        let _ = self.0.changes.send(Change::AgentEnded(info, ending.report));
        self.0.load.send_modify(|load| load.agents -= 1);
    }

    /// What a sub-agent has done so far, or in all. None: it isn't one
    pub fn agent_steps(&self, id: u64) -> Option<Vec<Step>> {
        let state = self.state();
        let row = state.rows.iter().find(|row| row.info.id == id)?;
        Some(row.agent.as_ref()?.steps())
    }

    /// Its report, or the last text it wrote
    pub fn report(&self, id: u64) -> Option<String> {
        let state = self.state();
        let row = state.rows.iter().find(|row| row.info.id == id)?;
        Some(row.agent.as_ref()?.report.clone())
    }

    /// The sub-agents that run
    pub fn agents(&self) -> Vec<TaskInfo> {
        let state = self.state();
        let running = |row: &&Row| row.agent.is_some() && row.info.state == TaskState::Running;
        state.rows.iter().filter(running).map(Row::info).collect()
    }

    /// Wait for a task in the background
    fn watch(&self, id: u64, mut over: JoinHandle<Exit>, limit: Option<Duration>) {
        let tasks = self.clone();
        tokio::spawn(async move {
            let too_long = async {
                match limit {
                    Some(limit) => tokio::time::sleep(limit).await,
                    None => std::future::pending().await,
                }
            };
            let exit = tokio::select! {
                biased;
                exit = &mut over => exit,
                () = too_long => {
                    tasks.stop(id, StoppedBy::Limit);
                    over.await
                }
            };
            tasks.ended(id, exit.unwrap_or(Exit::Signal));
        });
    }

    fn ended(&self, id: u64, exit: Exit) {
        let mut state = self.state();
        let Some(row) = state.rows.iter_mut().find(|row| row.info.id == id) else {
            return;
        };
        if exit == Exit::Terminal
            && let Some(shell) = &row.shell
        {
            shell.output().note(&format!("[capy stopped it: {ASKED}]"));
        }
        let mut info = row.info();
        info.tail = notes::unforged(info.tail);
        if let Some(shell) = &row.shell {
            for note in shell.notes(&shell.output().text(TAIL_CHARS), exit) {
                info.tail = notes::added(info.tail, &note);
            }
        }
        info.state = match row.stopped_by {
            Some(_) => TaskState::Stopped,
            None => TaskState::Finished,
        };
        info.stopped_by = row.stopped_by;
        info.exit_code = match exit {
            Exit::Code(code) if row.stopped_by.is_none() => Some(code),
            _ => None,
        };
        row.info = info.clone();
        if row.log.is_some() {
            row.shell = None;
        }
        // Together, so whoever sees that nothing runs finds this change waiting
        let _ = self.0.changes.send(Change::Ended(info));
        self.0.load.send_modify(|load| load.running -= 1);
    }

    /// Ask a task to stop; it is killed if it doesn't. `ended` follows once it is gone. False when there is none, or it
    /// is over
    pub fn stop(&self, id: u64, by: StoppedBy) -> bool {
        let mut state = self.state();
        let row = state.rows.iter_mut().find(|row| row.info.id == id);
        row.is_some_and(|row| Self::stop_row(row, by, Shell::stop_gently))
    }

    fn stop_row(row: &mut Row, by: StoppedBy, stop: fn(&Arc<Shell>) -> bool) -> bool {
        let running = row.info.state == TaskState::Running;
        if let Some(agent) = row.agent.as_ref().filter(|_| running) {
            row.stopped_by.get_or_insert(by);
            agent.stop.notify_one();
            return true;
        }
        let Some(shell) = row.shell.as_ref().filter(|_| running) else {
            return false;
        };
        // Not when it is over already and only its end isn't known here yet
        let stopped = stop(shell);
        if stopped {
            row.stopped_by.get_or_insert(by);
        }
        stopped
    }

    /// Stop a task and wait until it is gone
    pub async fn stop_and_wait(&self, id: u64, by: StoppedBy) {
        self.stop(id, by);
        let over = |tasks: &Self| {
            tasks
                .get(id)
                .is_none_or(|info| info.state != TaskState::Running)
        };
        let mut load = self.0.load.subscribe();
        let _ = tokio::time::timeout(STOPPING, async {
            while !over(self) {
                let _ = load.changed().await;
            }
        })
        .await;
    }

    /// Stop the sub-agents that this turn started, and wait until they are gone
    pub async fn stop_agents(&self, turn: u64, by: StoppedBy) {
        let of_turn = |info: &TaskInfo| info.agent.as_ref().is_some_and(|agent| agent.turn == turn);
        for info in self.agents().iter().filter(|info| of_turn(info)) {
            self.stop(info.id, by);
        }
        let mut load = self.0.load.subscribe();
        // Not `wait_for`: it would ask while it holds the lock on `load`, which others take after the one on the tasks
        let gone = async {
            while self.agents().iter().any(of_turn) {
                let _ = load.changed().await;
            }
        };
        if tokio::time::timeout(STOPPING, gone).await.is_err() {
            tracing::warn!("sub-agents didn't stop in time");
        }
    }

    /// Kill the tasks that started after this one
    pub fn kill_after(&self, id: u64, by: StoppedBy) {
        let mut state = self.state();
        for row in state.rows.iter_mut().filter(|row| row.info.id > id) {
            Self::stop_row(row, by, |shell| shell.stop());
        }
    }

    /// Stop every task and wait until they are gone
    pub async fn finish(&self, by: StoppedBy) {
        for row in &mut self.state().rows {
            Self::stop_row(row, by, Shell::stop_gently);
        }
        let mut load = self.0.load.subscribe();
        let gone = load.wait_for(|load| load.running + load.agents == 0);
        if tokio::time::timeout(STOPPING, gone).await.is_err() {
            tracing::warn!("background tasks didn't stop in time");
        }
    }

    /// Commands and sub-agents
    pub fn running(&self) -> usize {
        let load = *self.0.load.borrow();
        load.running + load.agents
    }

    /// The user said something that the model hasn't got yet: a command it waits for goes to the background
    pub fn set_steered(&self, steered: bool) {
        self.0.load.send_if_modified(|load| {
            let changed = load.steered != steered;
            load.steered = steered;
            changed
        });
    }

    /// Where the logs go. None: the thread isn't saved
    pub fn set_logs(&self, dir: Option<PathBuf>) {
        self.state().logs = dir;
    }

    /// Where the sub-agents' folders go
    pub fn set_agents(&self, dir: Option<PathBuf>) {
        self.state().agents = dir;
    }

    /// The running tasks and the last ones that ended, by id
    pub fn list(&self) -> Vec<TaskInfo> {
        let state = self.state();
        let over = |row: &&Row| row.info.state != TaskState::Running;
        let skip = state.rows.iter().filter(over).count();
        let mut skip = skip.saturating_sub(LISTED);
        let shown = state.rows.iter().filter(|row| {
            let hide = skip > 0 && over(row);
            skip -= usize::from(hide);
            !hide
        });
        shown.map(Row::info).collect()
    }

    pub fn get(&self, id: u64) -> Option<TaskInfo> {
        let state = self.state();
        let row = state.rows.iter().find(|row| row.info.id == id)?;
        Some(row.info())
    }

    /// A task and the last `max` characters it printed
    pub fn output(&self, id: u64, max: usize) -> Option<(TaskInfo, String)> {
        let state = self.state();
        let row = state.rows.iter().find(|row| row.info.id == id)?;
        Some((row.info(), row.output(max)))
    }

    pub fn last_id(&self) -> u64 {
        self.state().last_id
    }

    /// The task this call has become, and whether it was moved. `after`: the last id before the call, because call ids
    /// can come again in another reply
    pub fn of_call(&self, call_id: &str, after: u64) -> Option<(u64, bool)> {
        let state = self.state();
        let mut rows = state.rows.iter();
        let row = rows.find(|row| row.info.id > after && row.info.call_id == call_id)?;
        Some((row.info.id, row.moved))
    }

    /// Take in a record of a thread that is opened again. `report`: of a sub-agent that ended
    pub fn restore(&self, info: &TaskInfo, report: &str) {
        let mut state = self.state();
        state.last_id = state.last_id.max(info.id);
        let is_agent = info.agent.is_some();
        let row = Row {
            info: info.clone(),
            since: Instant::now(),
            moved: false,
            log: state.log_of(info.id).filter(|_| !is_agent),
            shell: None,
            stopped_by: None,
            agent: is_agent.then(|| AgentRow {
                stop: Arc::default(),
                transcript: None,
                dir: state.agent_dir(info.id),
                report: report.to_string(),
            }),
        };
        if let Some(known) = state.rows.iter_mut().find(|row| row.info.id == info.id) {
            *known = row;
        } else {
            state.rows.push(row);
        }
    }

    /// What a sub-agent took, from the record. The one of its end has the sum, if there is one
    pub fn restore_usage(&self, id: u64, usage: Usage) {
        let mut state = self.state();
        let row = state.rows.iter_mut().find(|row| row.info.id == id);
        let running = row.filter(|row| row.info.state == TaskState::Running);
        if let Some(agent) = running.and_then(|row| row.info.agent.as_mut()) {
            agent.usage.add(usage);
        }
    }

    /// After the last record: what was still running when the thread's process went away. Nothing is known of the
    /// commands, and their pids may be somebody else's by now, so nothing is done to them either. A sub-agent ended with
    /// the process. With each comes the last text a sub-agent wrote
    pub fn lost(&self) -> Vec<(TaskInfo, String)> {
        let mut state = self.state();
        let mut lost = Vec::new();
        for row in &mut state.rows {
            if row.info.state == TaskState::Running {
                row.info.elapsed_ms = None;
                match &mut row.agent {
                    Some(agent) => {
                        let steps = agent.steps();
                        agent.report = subagent::last_text(&steps).trim().to_string();
                        row.info.state = TaskState::Stopped;
                        row.info.stopped_by = Some(StoppedBy::Crash);
                        row.info.tail = short_tail(&agent.report);
                    }
                    None => {
                        row.info.state = TaskState::Unknown;
                        row.info.tail = tail(&row.output(TAIL_CHARS));
                    }
                }
                let report = row.agent.as_ref().map(|agent| agent.report.clone());
                lost.push((row.info.clone(), report.unwrap_or_default()));
            }
        }
        lost
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.0.state)
    }
}

impl News {
    pub async fn next(&mut self) -> Change {
        match self.changes.recv().await {
            Some(change) => change,
            // Not while self.tasks holds a sender
            None => std::future::pending().await,
        }
    }

    pub fn try_next(&mut self) -> Option<Change> {
        self.changes.try_recv().ok()
    }
}

impl Drop for News {
    fn drop(&mut self) {
        self.tasks.kill_after(0, StoppedBy::Quit);
    }
}

impl State {
    /// The next number. A log or a folder may be there whose record was lost in a crash, or skipped by an older version
    fn new_id(&mut self) -> u64 {
        loop {
            self.last_id += 1;
            let id = self.last_id;
            let taken = [self.log_of(id), self.agent_dir(id)];
            if !taken.iter().flatten().any(|path| path.exists()) {
                return id;
            }
        }
    }

    fn log_of(&self, id: u64) -> Option<PathBuf> {
        let dir = self.logs.as_ref()?;
        Some(dir.join(format!("{id}.log")))
    }

    fn agent_dir(&self, id: u64) -> Option<PathBuf> {
        Some(self.agents.as_ref()?.join(id.to_string()))
    }
}

/// The end of a report, as short as the end of a command's output
fn short_tail(report: &str) -> String {
    let skip = report.chars().count().saturating_sub(TAIL_CHARS);
    let report: String = report.chars().skip(skip).collect();
    tail(&report)
}

impl TaskInfo {
    /// `agent 3` or `task 3`
    pub fn name(&self) -> String {
        match self.agent {
            Some(_) => format!("agent {}", self.id),
            None => format!("task {}", self.id),
        }
    }

    /// `finished with exit code 0 after 2m 5s`
    pub fn outcome(&self) -> String {
        if let Some(agent) = &self.agent {
            return self.agent_outcome(agent);
        }
        let what = match (self.state, self.stopped_by) {
            (TaskState::Running, _) => "is running",
            (TaskState::Finished, _) => match self.exit_code {
                Some(code) => &format!("finished with exit code {code}"),
                None => "was killed by a signal",
            },
            (TaskState::Stopped, Some(StoppedBy::User)) => "was stopped by the user",
            (TaskState::Stopped, Some(StoppedBy::Model)) => "was stopped",
            (TaskState::Stopped, Some(StoppedBy::Limit)) => "was stopped at its time limit",
            (TaskState::Stopped, _) => "was stopped because capy was closed",
            (TaskState::Unknown, _) => {
                return "was running when capy stopped unexpectedly, so its result is unknown. It may \
                        have finished, failed, or still be running: check before you repeat it"
                    .to_string();
            }
        };
        self.timed(what)
    }

    fn timed(&self, what: &str) -> String {
        match (self.state, self.elapsed_ms) {
            (_, None) => what.to_string(),
            (TaskState::Running, Some(ms)) => format!("{what} for {}", duration(ms)),
            (_, Some(ms)) => format!("{what} after {}", duration(ms)),
        }
    }

    fn agent_outcome(&self, agent: &AgentInfo) -> String {
        let what = match (self.state, self.stopped_by) {
            (TaskState::Running, _) => "is running",
            (TaskState::Stopped, Some(StoppedBy::User)) => "was stopped by the user",
            (TaskState::Stopped, Some(StoppedBy::Model)) => "was stopped",
            (TaskState::Stopped | TaskState::Unknown, _) => {
                "was interrupted because capy stopped while it ran"
            }
            (TaskState::Finished, _) => match (&agent.error, agent.limit) {
                (Some(error), _) => return format!("{}: {error}", self.timed("failed")),
                (None, Some(limit)) => {
                    let limit = match limit {
                        Limit::Requests => "limit of requests",
                        Limit::Time | Limit::Other => "time limit",
                    };
                    let finished = self.timed("finished");
                    return format!("{finished}, at its {limit}: the report is partial");
                }
                (None, None) => "finished",
            },
        };
        self.timed(what)
    }
}

fn duration(ms: u64) -> String {
    let s = ms / 1000;
    match (s / 3600, s / 60 % 60, s % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s}s"),
        (h, m, _) => format!("{h}h {m}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::tests::{eventually, is_asleep, is_running, long_sleep};

    const MINUTE: Duration = Duration::from_secs(60);

    async fn run(tasks: &Tasks, command: &str) -> Waited {
        let run = tasks.run("c1", command, MINUTE, true, 1000);
        run.await.unwrap()
    }

    async fn ended(news: &mut News) -> TaskInfo {
        loop {
            if let Change::Ended(task) = news.next().await {
                return task;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_moved_command_goes_on_where_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("tasks");
        let (tasks, mut news) = Tasks::new(dir.path());
        tasks.set_logs(Some(logs.clone()));
        tasks.set_steered(true);
        let command = "echo one; until [ -e go ]; do sleep 0.02; done; echo two; exit 3";
        let begin = Instant::now();
        let waited = run(&tasks, command).await;
        assert!(begin.elapsed() >= GRACE);
        let output = "one".to_string();
        assert_eq!(waited, Waited::Moved { id: 1, output });
        let Change::Started(started) = news.next().await else {
            panic!("it didn't start");
        };
        assert_eq!((started.id, started.state), (1, TaskState::Running));
        assert_eq!(tasks.of_call("c1", 0), Some((1, true)));
        assert_eq!(tasks.of_call("c1", 1), None);
        std::fs::write(dir.path().join("go"), "").unwrap();
        let task = ended(&mut news).await;
        assert_eq!((task.state, task.exit_code), (TaskState::Finished, Some(3)));
        assert_eq!(task.tail, "one\ntwo");
        assert!(task.elapsed_ms.unwrap() >= 1000);
        // From the beginning, and private
        let log = logs.join("1.log");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "one\ntwo\n");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(log.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(tasks.output(1, 100).unwrap().1, "one\ntwo\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_is_only_moved_when_it_can_be() {
        let (tasks, mut news) = Tasks::new(".");
        tasks.set_steered(true);
        // Over before the grace is
        let quick = run(&tasks, "echo hi").await;
        assert!(matches!(quick, Waited::Finished { output, .. } if output == "hi\n"));
        let fixed = tasks.run("c1", "sleep 1.3", MINUTE, false, 100);
        assert!(matches!(fixed.await, Ok(Waited::Finished { .. })));
        // No room: it moves once there is some
        for _ in 0..MAX_RUNNING {
            tasks.start("c", &long_sleep(), None).unwrap();
        }
        assert!(tasks.start("c", "true", None).is_err());
        let waiting = tasks.clone();
        let mut call = tokio::spawn(async move { run(&waiting, "sleep 30").await });
        let early = tokio::time::timeout(Duration::from_millis(1300), &mut call).await;
        assert!(early.is_err());
        tasks.stop(2, StoppedBy::User);
        assert!(matches!(call.await.unwrap(), Waited::Moved { id: 5, .. }));
        assert_eq!(ended(&mut news).await.id, 2);
        tasks.finish(StoppedBy::Quit).await;
        assert_eq!(tasks.running(), 0);
    }

    /// The command ends, the wait is cancelled, or the limit comes about when it would be moved. It is always exactly
    /// one of these, and nothing is left running that nobody knows of
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn moving_races_with_every_other_end() {
        let marker = long_sleep();
        let mut calls = Vec::new();
        for step in 0..30u64 {
            let marker = marker.clone();
            calls.push(tokio::spawn(async move {
                let (tasks, mut news) = Tasks::new(".");
                tasks.set_steered(true);
                let edge = Duration::from_millis(970 + step / 3 * 6);
                let (command, limit) = match step % 3 {
                    0 => (format!("sleep {}", edge.as_secs_f64()), MINUTE),
                    _ => (
                        format!("{marker} & wait"),
                        if step % 3 == 1 { edge } else { MINUTE },
                    ),
                };
                let call = tasks.run("c1", &command, limit, true, 100);
                let waited = if step % 3 == 2 {
                    tokio::time::timeout(edge, call).await.ok()
                } else {
                    Some(call.await)
                };
                let is_task = tasks.of_call("c1", 0).is_some();
                match waited.map(Result::unwrap) {
                    Some(Waited::Moved { .. }) => assert!(is_task),
                    Some(_) => assert!(!is_task),
                    // Cancelled: a task or stopped, either is told by of_call
                    None => {}
                }
                assert_eq!(tasks.list().len(), usize::from(is_task));
                if is_task {
                    tasks.stop(1, StoppedBy::User);
                    let task = ended(&mut news).await;
                    assert_ne!(task.state, TaskState::Running);
                }
                assert_eq!(tasks.running(), 0);
                assert!(news.try_next().is_none());
            }));
        }
        for call in calls {
            call.await.unwrap();
        }
        eventually("nothing is left", || !is_running(&marker));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_says_who_stopped_it() {
        let (tasks, mut news) = Tasks::new(".");
        let sleep = long_sleep();
        // bash itself is over at once here, and would say 0
        tasks.start("a", &format!("{sleep} & true"), None).unwrap();
        eventually("it runs", || is_asleep(&sleep));
        assert!(tasks.stop(1, StoppedBy::User));
        tasks.stop(1, StoppedBy::Model);
        let task = ended(&mut news).await;
        assert_eq!(task.state, TaskState::Stopped);
        assert_eq!(
            (task.stopped_by, task.exit_code),
            (Some(StoppedBy::User), None)
        );
        eventually("all of it is gone", || !is_running(&sleep));
        assert!(!tasks.stop(1, StoppedBy::User) && !tasks.stop(9, StoppedBy::User));

        let limit = Some(Duration::from_millis(200));
        tasks.start("b", "echo so far; sleep 50", limit).unwrap();
        let task = ended(&mut news).await;
        assert_eq!(task.stopped_by, Some(StoppedBy::Limit));
        assert_eq!(task.outcome(), "was stopped at its time limit after 0s");
        assert_eq!(task.tail, "so far");

        tasks.start("c", "kill -9 $$", None).unwrap();
        let task = ended(&mut news).await;
        assert_eq!((task.state, task.exit_code), (TaskState::Finished, None));

        // With the session go its tasks
        let sleep = long_sleep();
        tasks.start("d", &sleep, None).unwrap();
        eventually("it runs", || is_asleep(&sleep));
        drop(news);
        eventually("it is gone", || !is_running(&sleep));
    }

    #[tokio::test]
    async fn a_log_that_is_there_already_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("1.log"), "from before a crash").unwrap();
        let (tasks, mut news) = Tasks::new(".");
        tasks.set_logs(Some(dir.path().into()));
        assert_eq!(tasks.start("a", "echo new", None).unwrap(), 2);
        ended(&mut news).await;
        let old = std::fs::read_to_string(dir.path().join("1.log")).unwrap();
        assert_eq!(old, "from before a crash");
    }

    #[test]
    fn times_and_unknown_values_read_well() {
        let shown = [0, 59_999, 60_000, 3_725_000].map(duration);
        assert_eq!(shown, ["0s", "59s", "1m 0s", "1h 2m"]);
        // From a newer capy
        let state: TaskState = serde_json::from_str("\"paused\"").unwrap();
        assert_eq!(state, TaskState::Unknown);
    }
}
