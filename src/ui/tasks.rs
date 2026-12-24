//! Background tasks in the TUI: the label on the input box's top border, the line about a task that ended, the `/tasks`
//! page with the output of each, and the question before quitting would stop one. The session has the tasks
//! (docs/design/background-tasks.md); the client asks it again every second while a page about them is open

use std::time::{Duration, Instant};

use super::palette::{Choice, Page, Picker, TaskRow, TextPage};
use super::toast::ToastKind;
use super::{App, OpenPage, Sent};
use crate::session::{Command, Response};
use crate::tasks::{StoppedBy, TaskInfo, TaskState};
use crate::thread::now_ms;

/// How often an open page about tasks is brought up to date
const REFRESH: Duration = Duration::from_secs(1);

const OLD_PROCESS: &str = "This thread's background process is an older capy without background tasks. It changes to \
                           this version when nothing runs in it";
/// Why the thread can't be left for another one
pub const LEAVING_STOPS: &str = "A background task is still running, and leaving this thread would stop it. Wait \
                                 until it is done, or stop it in /tasks";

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
    let noun = if n == 1 { "task" } else { "tasks" };
    let time = only(tasks).map(|ms| format!(" {n} {noun} running · {} ", clock(ms)));
    let others = [format!(" {n} {noun} running "), format!(" {n} {noun} ")];
    match n {
        0 => Vec::new(),
        _ => time.into_iter().chain(others).collect(),
    }
}

/// What became of a task, in a word
fn word(task: &TaskInfo) -> &'static str {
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

/// The line in the message area about a task that ended. Its first character says how (see messages/layout.rs)
pub fn notice(task: &TaskInfo) -> String {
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
pub struct TaskText {
    pub command: String,
    pub state: (String, String),
    pub running: bool,
    pub saved: bool,
    pub output: String,
}

impl TaskText {
    pub fn new(task: &TaskInfo, output: String, saved: bool, stopping: bool) -> Self {
        Self {
            command: task.command.clone(),
            state: state(task, stopping),
            running: task.state == TaskState::Running,
            saved,
            output: plain(&output),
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
        let (task, output) = match self.request(Command::TaskOutput { id }) {
            Ok(Response::TaskOutput { task, output, .. }) => (task, output),
            Ok(_) => return,
            Err(e) => match &mut self.page {
                Some(open) => return open.page.fail(e.message),
                None => return,
            },
        };
        let text = TaskText::new(&task, output, self.is_saved(), false);
        let below = self.page.take();
        self.page = Some(OpenPage {
            page: Page::Text(TextPage::task(id, text)),
            line: below.as_ref().and_then(|open| open.line.clone()),
            below: below.map(Box::new),
        });
        self.refreshed = Instant::now();
    }

    pub(super) fn stop_task(&mut self, id: u64) {
        match self.request(Command::TaskStop { id }) {
            Ok(_) => {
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
            Page::Picker(_) => None,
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
        let saved = self.is_saved();
        let page = self.page.as_mut().map(|open| &mut open.page);
        match (page, response) {
            (Some(Page::Picker(picker)), Response::Tasks { tasks }) => {
                picker.update_tasks(rows(tasks));
            }
            (Some(Page::Text(page)), Response::TaskOutput { task, output, .. }) => {
                let stopping = page.is_stopping();
                page.update_task(task.id, TaskText::new(&task, output, saved, stopping));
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
            self.quitting = Some(Picker::quit(self.tasks.len()));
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
}
