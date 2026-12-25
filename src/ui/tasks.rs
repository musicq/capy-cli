//! Background tasks and sub-agents in the TUI: the label on the input box's top border, the line about a task that ended, the `/tasks`
//! page with the output of each, and the question before quitting would stop one. The session has the tasks
//! (docs/design/background-tasks.md); the client asks it again every second while a page about them is open

use std::time::{Duration, Instant};

use super::model_label::short_name;
use super::palette::{Choice, Page, Picker, TaskRow, TextPage};
use super::toast::ToastKind;
use super::usage_meter::{Cost, format_cost, format_tokens, model_cost};
use super::{App, OpenPage, Sent};
use crate::session::{Command, Response};
use crate::subagent::{AgentInfo, Limit, Step};
use crate::tasks::{StoppedBy, TaskInfo, TaskState};
use crate::thread::now_ms;

/// How often an open page about tasks is brought up to date
const REFRESH: Duration = Duration::from_secs(1);

const OLD_PROCESS: &str = "This thread's background process is an older capy without background tasks. It changes to \
                           this version when nothing runs in it";

/// Why something that would stop these tasks doesn't happen: `quitting stops`, `leaving this thread would stop`
pub fn would_stop(tasks: &[TaskInfo], what: &str) -> String {
    let them = if tasks.len() == 1 { "it" } else { "them" };
    format!("{} still running, and {what} {them}", running(tasks))
}

/// Why the thread can't be left for another one
pub fn leaving_stops(tasks: &[TaskInfo]) -> String {
    let why = would_stop(tasks, "leaving this thread would stop");
    match tasks.len() {
        1 => format!("{why}. Wait until it is done, or stop it in /tasks"),
        _ => format!("{why}. Wait until they are done, or stop them in /tasks"),
    }
}

/// `2 agents and 1 task are`, for the start of a sentence
pub fn running(tasks: &[TaskInfo]) -> String {
    let agents = tasks.iter().filter(|task| task.agent.is_some()).count();
    let agent = |n| if n == 1 { "agent" } else { "agents" };
    match (agents, tasks.len() - agents) {
        (0, 1) => "A background task is".to_string(),
        (0, n) => format!("{n} background tasks are"),
        (1, 0) => "1 agent is".to_string(),
        (n, 0) => format!("{n} agents are"),
        (n, 1) => format!("{n} {} and 1 task are", agent(n)),
        (n, m) => format!("{n} {} and {m} tasks are", agent(n)),
    }
}

/// The answer that quits all the same
fn stop_and_quit(tasks: &[TaskInfo]) -> String {
    let agents = tasks.iter().filter(|task| task.agent.is_some()).count();
    let what = match (agents, tasks.len() - agents) {
        (0, 1) => "the task",
        (0, _) => "the tasks",
        (1, 0) => "the agent",
        (_, 0) => "the agents",
        _ => "them all",
    };
    format!("Stop {what} and quit")
}

/// `0:24`, `12:05`, `1:02:03`
pub fn clock(ms: u64) -> String {
    let s = ms / 1000;
    match s / 3600 {
        0 => format!("{}:{:02}", s / 60, s % 60),
        h => format!("{h}:{:02}:{:02}", s / 60 % 60, s % 60),
    }
}

/// How long a task has run or ran
fn elapsed(task: &TaskInfo) -> Option<u64> {
    match task.state {
        // By the wall clock, which the process and this client share: what the event said is long out of date
        TaskState::Running => Some(now_ms().saturating_sub(task.started_ms)),
        _ => task.elapsed_ms,
    }
}

/// How long the only running task has run. Several have no time on the border
pub fn only(tasks: &[TaskInfo]) -> Option<u64> {
    match tasks {
        [task] => elapsed(task),
        _ => None,
    }
}

/// The label on the input box's border, longest form first
pub fn labels(tasks: &[TaskInfo]) -> Vec<String> {
    let n = tasks.len();
    let agents = tasks.iter().filter(|task| task.agent.is_some()).count();
    let count = |n: usize, one: &str| match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {one}s")),
    };
    let what: Vec<String> = [count(agents, "agent"), count(n - agents, "task")]
        .into_iter()
        .flatten()
        .collect();
    let short = match agents {
        0 => format!(" {} ", what.concat()),
        _ => format!(" {n} running "),
    };
    let what = what.join(", ");
    let time = only(tasks).map(|ms| format!(" {what} running · {} ", clock(ms)));
    let others = [format!(" {what} running "), short];
    match n {
        0 => Vec::new(),
        _ => time.into_iter().chain(others).collect(),
    }
}

/// What became of a task, in a word
fn word(task: &TaskInfo) -> &'static str {
    if let Some(agent) = &task.agent {
        return match (task.state, task.stopped_by) {
            (TaskState::Running, _) => "running",
            (TaskState::Finished, _) if agent.error.is_some() => "failed",
            (TaskState::Finished, _) if agent.limit.is_some() => "partial",
            (TaskState::Finished, _) => "done",
            (TaskState::Stopped, Some(StoppedBy::User | StoppedBy::Model)) => "stopped",
            (TaskState::Stopped | TaskState::Unknown, _) => "interrupted",
        };
    }
    match (task.state, task.exit_code) {
        (TaskState::Running, _) => "running",
        (TaskState::Finished, Some(0)) => "done",
        (TaskState::Finished, Some(_)) => "failed",
        (TaskState::Finished, None) => "killed",
        (TaskState::Stopped, _) => "stopped",
        (TaskState::Unknown, _) => "unknown",
    }
}

/// `a · b · c` of the parts that are there
fn join(parts: impl IntoIterator<Item = Option<String>>) -> String {
    let parts: Vec<String> = parts.into_iter().flatten().collect();
    parts.join(" · ")
}

fn tokens(agent: &AgentInfo) -> Option<String> {
    let total = agent.usage.total();
    (total > 0).then(|| format_tokens(total))
}

/// How a sub-agent is doing, for the second line of its row: `0:24 · 86.4k tokens · grep  expire  in src`,
/// `done · 1:12 · 340.2k tokens`. It names the model only if that isn't the thread's
pub fn agent_state(task: &TaskInfo, stopping: bool) -> String {
    let Some(agent) = &task.agent else {
        return String::new();
    };
    let model = agent.other_model.then(|| {
        let id = agent
            .model
            .split_once('/')
            .map_or(&*agent.model, |(_, id)| id);
        short_name(id)
    });
    let time = elapsed(task).map(clock);
    if task.state != TaskState::Running {
        let word = match word(task) {
            "failed" => "✗ failed",
            word => word,
        };
        return join([Some(word.to_string()), model, time, tokens(agent)]);
    }
    if stopping {
        return join([model, Some("stopping…".into())]);
    }
    if agent.requests == 0 && agent.doing.is_none() {
        return join([model, Some("starting…".into())]);
    }
    join([model, time, tokens(agent), agent.doing.clone()])
}

fn agent_notice(task: &TaskInfo, agent: &AgentInfo) -> String {
    let (mark, what) = match (word(task), task.stopped_by) {
        ("done", _) => ('✓', "finished"),
        ("partial", _) if agent.limit.is_some() => ('✓', "finished with a partial report"),
        ("failed", _) => ('✗', "failed"),
        ("stopped", Some(StoppedBy::Model)) => ('■', "was stopped by the model"),
        ("stopped", _) => ('■', "was stopped"),
        _ => {
            let id = task.id;
            return format!("■ agent {id} was interrupted: capy stopped while it ran");
        }
    };
    join([
        Some(format!("{mark} agent {} {what}", task.id)),
        task.elapsed_ms.map(clock),
    ])
}

/// The line in the message area about a task that ended. Its first character says how (see messages/layout.rs)
pub fn notice(task: &TaskInfo) -> String {
    if let Some(agent) = &task.agent {
        return agent_notice(task, agent);
    }
    let id = task.id;
    let (mark, what) = match (task.state, task.stopped_by) {
        (TaskState::Finished, _) => match task.exit_code {
            Some(0) => ('✓', "finished"),
            Some(_) => ('✗', "failed"),
            None => ('✗', "was killed"),
        },
        (TaskState::Stopped, Some(StoppedBy::Limit)) => ('✗', "was stopped at its time limit"),
        (TaskState::Stopped, Some(StoppedBy::Quit)) => ('■', "was stopped because capy was closed"),
        (TaskState::Stopped, Some(StoppedBy::Model)) => ('■', "was stopped by the model"),
        (TaskState::Stopped, _) => ('■', "was stopped"),
        (TaskState::Unknown | TaskState::Running, _) => (
            '?',
            "has an unknown result: capy stopped unexpectedly while it ran",
        ),
    };
    join([
        Some(format!("{mark} task {id} {what}")),
        task.elapsed_ms.map(clock),
        task.exit_code.map(|code| format!("exit {code}")),
    ])
}

/// The state on a task's own page
fn state(task: &TaskInfo, stopping: bool) -> (String, String) {
    let word = match task.state {
        TaskState::Running if stopping => "stopping",
        TaskState::Unknown => "unknown, because capy stopped unexpectedly while it ran",
        _ => word(task),
    };
    let rest: Vec<String> = [
        elapsed(task).map(clock),
        task.exit_code.map(|code| format!("exit {code}")),
    ]
    .into_iter()
    .flatten()
    .map(|part| format!(", {part}"))
    .collect();
    (word.to_string(), rest.concat())
}

fn rows(mut tasks: Vec<TaskInfo>) -> Vec<TaskRow> {
    // Those that run first, then the last ones that ended
    tasks.sort_by_key(|task| match task.state {
        TaskState::Running => (0, task.id),
        _ => (1, u64::MAX - task.id),
    });
    let row = |task: TaskInfo| TaskRow {
        id: task.id,
        kind: if task.agent.is_some() { "agent" } else { "" },
        command: task
            .command
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        state: match elapsed(&task) {
            Some(ms) => format!("{} {}", word(&task), clock(ms)),
            None => word(&task).to_string(),
        },
    };
    tasks.into_iter().map(row).collect()
}

/// The task page's text: what stands above the output, and the output
#[derive(Clone)]
pub struct TaskText {
    pub command: String,
    pub state: (String, String),
    pub running: bool,
    pub saved: bool,
    pub output: String,
    /// It is a sub-agent: this is on its page instead of the output
    pub agent: Option<AgentText>,
}

/// A sub-agent's page
#[derive(Clone)]
pub struct AgentText {
    /// `explore · deepseek-flash high · running, 0:24 · 7 requests · 86.4k tokens · $0.01`
    pub about: String,
    pub steps: Vec<Step>,
    /// Why there is no report, or not a whole one, and whether it failed
    pub end: Option<(String, bool)>,
}

impl AgentText {
    fn new(
        task: &TaskInfo,
        agent: &AgentInfo,
        steps: Vec<Step>,
        cost: Cost,
        stopping: bool,
    ) -> Self {
        let id = agent
            .model
            .split_once('/')
            .map_or(&*agent.model, |(_, id)| id);
        let effort = agent.effort.as_ref().map(|effort| format!(" {effort}"));
        let requests = match agent.requests {
            1 => "1 request".to_string(),
            n => format!("{n} requests"),
        };
        let word = if stopping && task.state == TaskState::Running {
            "stopping"
        } else {
            word(task)
        };
        let time = elapsed(task).map(|ms| format!(", {}", clock(ms)));
        let about = join([
            Some(agent.kind.clone()),
            Some(format!("{id}{}", effort.unwrap_or_default())),
            Some(format!("{word}{}", time.unwrap_or_default())),
            Some(requests),
            tokens(agent),
            (cost != Cost::Unknown).then(|| format_cost(cost)),
        ]);
        let end = match (&agent.error, agent.limit) {
            (Some(error), _) => Some((format!("✗ {error}"), true)),
            (None, Some(limit)) if task.state == TaskState::Finished => {
                let limit = match limit {
                    Limit::Requests => "limit of requests",
                    Limit::Time | Limit::Other => "time limit",
                };
                Some((
                    format!("It reached its {limit}, so the report is partial."),
                    false,
                ))
            }
            _ => None,
        };
        Self { about, steps, end }
    }
}

impl TaskText {
    pub fn new(task: &TaskInfo, output: String, saved: bool, stopping: bool) -> Self {
        Self {
            command: task.command.clone(),
            state: state(task, stopping),
            running: task.state == TaskState::Running,
            saved,
            output: plain(&output),
            agent: None,
        }
    }

    /// The beginning was left out
    pub fn is_cut(&self) -> bool {
        match &self.agent {
            Some(agent) => agent
                .steps
                .iter()
                .any(|step| matches!(step, Step::Gap { .. })),
            None => self.output.starts_with("... ("),
        }
    }

    pub fn keep_output_of(&mut self, old: Self) {
        self.output = old.output;
        if let (Some(agent), Some(old)) = (&mut self.agent, old.agent) {
            agent.steps = old.steps;
        }
    }
}

/// What a terminal would leave of this output: no colours, and of a progress line only its last state
fn plain(output: &str) -> String {
    let mut text = String::with_capacity(output.len());
    let mut chars = output.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            text.push(c);
            continue;
        }
        match chars.next() {
            // ESC [ … letter
            Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
            // ESC ] … BEL, or … ESC \
            Some(']') => loop {
                match chars.next() {
                    Some('\x1b') => {
                        chars.next_if_eq(&'\\');
                        break;
                    }
                    None | Some('\x07') => break,
                    _ => {}
                }
            },
            _ => {}
        }
    }
    let line = |line: &str| {
        let last = line.rsplit('\r').find(|part| !part.is_empty());
        let mut shown = String::new();
        for c in last.unwrap_or("").chars() {
            match c {
                '\t' => {
                    let column = shown.chars().count();
                    shown.push_str(&" ".repeat(8 - column % 8));
                }
                c if c.is_control() => {}
                c => shown.push(c),
            }
        }
        shown
    };
    text.trim_end()
        .split('\n')
        .map(line)
        .collect::<Vec<_>>()
        .join("\n")
}

impl App {
    /// `/tasks`
    pub(super) fn open_tasks(&mut self) -> Result<(), String> {
        if !self.can("tasks") {
            return Err(OLD_PROCESS.to_string());
        }
        match self.request(Command::TaskList) {
            Ok(Response::Tasks { tasks }) => {
                self.open_page(Page::Picker(Picker::tasks(rows(tasks))));
                self.refreshed = Instant::now();
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) => Err(e.message),
        }
    }

    /// A row of that page was chosen: its output, over the list
    pub(super) fn open_task(&mut self, id: u64) {
        let (task, output, steps) = match self.request(Command::TaskOutput { id }) {
            Ok(Response::TaskOutput {
                task,
                output,
                steps,
            }) => (task, output, steps),
            Ok(_) => return,
            Err(e) => match &mut self.page {
                Some(open) => return open.page.fail(e.message),
                None => return self.toast.show(ToastKind::Error, e.message),
            },
        };
        let text = self.task_text(&task, output, steps, false);
        let below = self.page.take();
        self.page = Some(OpenPage {
            page: Page::Text(TextPage::task(id, text)),
            line: below.as_ref().and_then(|open| open.line.clone()),
            below: below.map(Box::new),
        });
        self.refreshed = Instant::now();
    }

    fn task_text(
        &self,
        task: &TaskInfo,
        output: String,
        steps: Vec<Step>,
        stopping: bool,
    ) -> TaskText {
        let mut text = TaskText::new(task, output, self.is_saved(), stopping);
        text.agent = task.agent.as_ref().map(|agent| {
            // Its requests are in the thread's usage, with the prices of their models
            let mut models = self.usage.iter().map(|(model, _)| model);
            let model = models.find(|model| model.name == agent.model);
            let cost = model.map_or(Cost::Unknown, |model| model_cost(agent.usage, model.price));
            AgentText::new(task, agent, steps, cost, stopping)
        });
        text
    }

    /// Bring the rows of the running sub-agents up to date: their time goes on. Returns whether one changed
    pub(super) fn update_agents(&mut self) -> bool {
        let mut changed = false;
        for task in self.tasks.iter().filter(|task| task.agent.is_some()) {
            let state = agent_state(task, self.stopping.contains(&task.id));
            changed |= self.messages.update_agent(task.id, &task.command, &state);
        }
        changed
    }

    /// When the time in one of those rows changes next
    pub(super) fn next_agent_second(&self) -> Option<Duration> {
        let agents = self.tasks.iter().filter(|task| task.agent.is_some());
        let left = agents.filter_map(elapsed).map(|ms| 1000 - ms % 1000);
        left.min().map(Duration::from_millis)
    }

    pub(super) fn stop_task(&mut self, id: u64) {
        match self.request(Command::TaskStop { id }) {
            Ok(_) => {
                self.stopping.push(id);
                if let Some(Page::Text(page)) = self.shown_page() {
                    page.stopping(id);
                }
                self.refresh_soon();
            }
            Err(e) => self.toast.show(ToastKind::Error, e.message),
        }
    }

    /// What the open page wants to know again
    fn wanted(&self) -> Option<Command> {
        if self.is_asking() {
            return None;
        }
        match &self.page.as_ref()?.page {
            Page::Picker(picker) if picker.lists_tasks() => Some(Command::TaskList),
            Page::Text(text) => text.running_task().map(|id| Command::TaskOutput { id }),
            _ => None,
        }
    }

    /// When the open page is due to be brought up to date. None: it never is
    pub(super) fn next_refresh(&self) -> Option<Duration> {
        self.wanted()
            .filter(|_| !self.is_refreshing())
            .map(|_| REFRESH.saturating_sub(self.refreshed.elapsed()))
    }

    fn is_refreshing(&self) -> bool {
        self.waiting
            .iter()
            .any(|(sent, _)| matches!(sent, Sent::Refresh))
    }

    pub(super) fn refresh_soon(&mut self) {
        if let Some(earlier) = Instant::now().checked_sub(REFRESH) {
            self.refreshed = earlier;
        }
    }

    /// Ask for it, without waiting for the answer
    pub(super) fn refresh_page(&mut self) {
        if self.next_refresh() != Some(Duration::ZERO) {
            return;
        }
        if let Some(command) = self.wanted()
            && let Ok(reply) = self.client.start(&command)
        {
            self.refreshed = Instant::now();
            self.waiting.push((Sent::Refresh, reply));
        }
    }

    /// The answer. The page may be another one by now
    pub(super) fn on_refresh(&mut self, response: Response) {
        let stopping = match self.page.as_ref().map(|open| &open.page) {
            Some(Page::Text(page)) => page.is_stopping(),
            _ => false,
        };
        let (response, text) = match response {
            Response::TaskOutput {
                task,
                output,
                steps,
            } => {
                let text = self.task_text(&task, output, steps, stopping);
                (None, Some((task.id, text)))
            }
            other => (Some(other), None),
        };
        let page = self.page.as_mut().map(|open| &mut open.page);
        match (page, response) {
            (Some(Page::Picker(picker)), Some(Response::Tasks { tasks })) => {
                picker.update_tasks(rows(tasks));
            }
            (Some(Page::Text(page)), None) => {
                if let Some((id, text)) = text {
                    page.update_task(id, text);
                }
            }
            _ => {}
        }
    }

    /// Ending this client, or leaving the thread, would end the tasks: they run in this process, or in one that
    /// nobody could find again
    pub(super) fn leaving_stops_tasks(&self) -> bool {
        !self.tasks.is_empty() && !(self.client.is_remote() && self.is_saved())
    }

    /// Ctrl+C. Pressed again while it asks, it means it
    pub(super) fn quit(&mut self) {
        if self.quitting.is_some() || !self.leaving_stops_tasks() {
            self.exit = true;
        } else {
            self.quitting = Some(Picker::quit(
                would_stop(&self.tasks, "quitting stops"),
                stop_and_quit(&self.tasks),
            ));
        }
    }

    /// The answer to it
    pub(super) fn answer_quit(&mut self, action: super::PageAction) {
        match action {
            super::PageAction::Choose(Choice::Quit(true)) => self.exit = true,
            super::PageAction::Choose(_) | super::PageAction::Close => self.quitting = None,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(state: TaskState, exit_code: Option<i32>, stopped_by: Option<StoppedBy>) -> TaskInfo {
        TaskInfo {
            id: 1,
            command: "make\n  all".into(),
            call_id: "c1".into(),
            state,
            exit_code,
            stopped_by,
            started_ms: now_ms(),
            elapsed_ms: Some(124_900),
            tail: String::new(),
            agent: None,
        }
    }

    #[test]
    fn times() {
        let shown = [0, 24_999, 60_000, 725_000, 3_723_000].map(clock);
        assert_eq!(shown, ["0:00", "0:24", "1:00", "12:05", "1:02:03"]);
    }

    #[test]
    fn every_end_has_its_own_line() {
        use TaskState::*;
        let line = |state, code, by| notice(&task(state, code, by));
        assert_eq!(
            line(Finished, Some(0), None),
            "✓ task 1 finished · 2:04 · exit 0"
        );
        assert_eq!(
            line(Finished, Some(3), None),
            "✗ task 1 failed · 2:04 · exit 3"
        );
        assert_eq!(line(Finished, None, None), "✗ task 1 was killed · 2:04");
        assert_eq!(
            line(Stopped, None, Some(StoppedBy::User)),
            "■ task 1 was stopped · 2:04"
        );
        assert_eq!(
            line(Stopped, None, Some(StoppedBy::Limit)),
            "✗ task 1 was stopped at its time limit · 2:04"
        );
        let mut lost = task(Unknown, None, None);
        lost.elapsed_ms = None;
        assert_eq!(
            notice(&lost),
            "? task 1 has an unknown result: capy stopped unexpectedly while it ran"
        );
    }

    #[test]
    fn the_label_has_a_time_for_one_task_only() {
        let one = task(TaskState::Running, None, None);
        let long = labels(std::slice::from_ref(&one));
        assert_eq!(
            long,
            [" 1 task running · 0:00 ", " 1 task running ", " 1 task "]
        );
        let two = labels(&[one.clone(), one]);
        assert_eq!(two, [" 2 tasks running ", " 2 tasks "]);
        assert!(labels(&[]).is_empty());
    }

    #[test]
    fn output_looks_as_in_a_terminal() {
        assert_eq!(plain("\x1b[1;31mred\x1b[0m\tx\n"), "red     x");
        assert_eq!(plain("frame=1\rframe=2\r\nok\r\n"), "frame=2\nok");
        assert_eq!(plain("\x1b]0;title\x07a\x1b]8;;u\x1b\\b\x07"), "ab");
        assert_eq!(plain("a\n\n  b\n\n"), "a\n\n  b");
        assert_eq!(plain("\x1b["), "");
    }

    #[test]
    fn running_tasks_come_first() {
        let mut tasks = Vec::new();
        for (id, state) in [
            (1, TaskState::Finished),
            (2, TaskState::Running),
            (3, TaskState::Stopped),
            (4, TaskState::Running),
        ] {
            let mut task = task(state, None, None);
            task.id = id;
            tasks.push(task);
        }
        let rows = rows(tasks);
        let ids: Vec<u64> = rows.iter().map(|row| row.id).collect();
        assert_eq!(ids, [2, 4, 3, 1]);
        assert_eq!(rows[0].command, "make all");
        assert_eq!(rows[0].state, "running 0:00");
        assert_eq!(rows[2].state, "stopped 2:04");
    }

    fn agent(state: TaskState, change: impl FnOnce(&mut TaskInfo, &mut AgentInfo)) -> TaskInfo {
        let mut task = task(state, None, None);
        task.id = 3;
        task.command = "Find it".into();
        task.elapsed_ms = Some(72_000);
        let mut agent = AgentInfo {
            kind: "explore".into(),
            model: "anthropic/claude-haiku-5-5".into(),
            requests: 7,
            ..AgentInfo::default()
        };
        agent.usage.input = 340_200;
        change(&mut task, &mut agent);
        task.agent = Some(Box::new(agent));
        task
    }

    #[test]
    fn every_end_of_an_agent_has_its_own_line_and_row() {
        use TaskState::*;
        let by = |by| move |task: &mut TaskInfo, _: &mut AgentInfo| task.stopped_by = Some(by);
        let lost = "■ agent 3 was interrupted: capy stopped while it ran";
        for (task, line, row) in [
            (
                agent(Finished, |_, _| ()),
                "✓ agent 3 finished · 1:12",
                "done",
            ),
            (
                agent(Finished, |_, agent| agent.limit = Some(Limit::Time)),
                "✓ agent 3 finished with a partial report · 1:12",
                "partial",
            ),
            (
                agent(Finished, |_, agent| {
                    agent.limit = Some(Limit::Time);
                    agent.error = Some("no report".into());
                }),
                "✗ agent 3 failed · 1:12",
                "✗ failed",
            ),
            (
                agent(Stopped, by(StoppedBy::User)),
                "■ agent 3 was stopped · 1:12",
                "stopped",
            ),
            (
                agent(Stopped, by(StoppedBy::Model)),
                "■ agent 3 was stopped by the model · 1:12",
                "stopped",
            ),
            (agent(Stopped, by(StoppedBy::Quit)), lost, "interrupted"),
            (agent(Stopped, by(StoppedBy::Crash)), lost, "interrupted"),
            (agent(Unknown, |_, _| ()), lost, "interrupted"),
        ] {
            assert_eq!(notice(&task), line);
            let row = format!("{row} · 1:12 · 340.2k tokens");
            assert_eq!(agent_state(&task, true), row);
        }
    }

    #[test]
    fn a_running_agent_says_what_it_does_and_names_another_model() {
        let running = |change: fn(&mut TaskInfo, &mut AgentInfo)| {
            let task = agent(TaskState::Running, change);
            (agent_state(&task, false), agent_state(&task, true))
        };
        let new = |_: &mut TaskInfo, agent: &mut AgentInfo| {
            (agent.requests, agent.usage) = (0, Default::default());
        };
        let both = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(running(new), both("starting…", "stopping…"));
        let works: fn(&mut TaskInfo, &mut AgentInfo) =
            |_, agent| agent.doing = Some("grep  x  in src".into());
        assert_eq!(running(works).0, "0:00 · 340.2k tokens · grep  x  in src");
        let other: fn(&mut TaskInfo, &mut AgentInfo) = |_, agent| agent.other_model = true;
        assert_eq!(
            running(other),
            both("haiku 5.5 · 0:00 · 340.2k tokens", "haiku 5.5 · stopping…")
        );
        let ended = agent(TaskState::Finished, |_, agent| agent.other_model = true);
        assert_eq!(
            agent_state(&ended, false),
            "done · haiku 5.5 · 1:12 · 340.2k tokens"
        );
    }

    #[test]
    fn its_page_says_what_it_is_and_why_there_is_no_whole_report() {
        let text = |task: &TaskInfo, cost| {
            AgentText::new(task, task.agent.as_ref().unwrap(), Vec::new(), cost, false)
        };
        let task = agent(TaskState::Finished, |_, agent| {
            agent.effort = Some("high".into());
            agent.limit = Some(Limit::Requests);
        });
        let page = text(&task, Cost::Exact(0.0123));
        assert_eq!(
            page.about,
            "explore · claude-haiku-5-5 high · partial, 1:12 · 7 requests · 340.2k tokens · $0.01"
        );
        let why = "It reached its limit of requests, so the report is partial.";
        assert_eq!(page.end, Some((why.into(), false)));
        let task = agent(TaskState::Finished, |_, agent| {
            agent.requests = 1;
            agent.error = Some("returned 401".into());
        });
        let page = text(&task, Cost::Unknown);
        assert_eq!(
            page.about,
            "explore · claude-haiku-5-5 · failed, 1:12 · 1 request · 340.2k tokens"
        );
        assert_eq!(page.end, Some(("✗ returned 401".into(), true)));
    }

    #[test]
    fn agents_and_commands_are_counted_apart() {
        let a = || agent(TaskState::Running, |_, _| ());
        let c = || task(TaskState::Running, None, None);
        assert_eq!(
            labels(&[a()]),
            [
                " 1 agent running · 0:00 ",
                " 1 agent running ",
                " 1 running "
            ]
        );
        assert_eq!(
            labels(&[a(), a(), a()]),
            [" 3 agents running ", " 3 running "]
        );
        assert_eq!(
            labels(&[a(), a(), a(), c()]),
            [" 3 agents, 1 task running ", " 4 running "]
        );
        assert_eq!(labels(&[a(), c(), c()])[0], " 1 agent, 2 tasks running ");
        for (tasks, says, stop) in [
            (vec![a()], "1 agent is", "Stop the agent and quit"),
            (vec![a(), a()], "2 agents are", "Stop the agents and quit"),
            (
                vec![a(), a(), c()],
                "2 agents and 1 task are",
                "Stop them all and quit",
            ),
            (vec![c()], "A background task is", "Stop the task and quit"),
            (
                vec![c(), c()],
                "2 background tasks are",
                "Stop the tasks and quit",
            ),
        ] {
            assert_eq!((&*running(&tasks), &*stop_and_quit(&tasks)), (says, stop));
        }
        assert_eq!(
            leaving_stops(&[a(), c()]),
            "1 agent and 1 task are still running, and leaving this thread would stop them. Wait until they are \
             done, or stop them in /tasks"
        );
    }
}
