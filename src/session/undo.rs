//! `/undo` and `/redo` (docs/design/undo.md): the user takes back their last message and everything after it.
//!
//! Nothing is removed from the journal. A `turns_undone` record says from which turn on the records before it don't
//! count any more, and a `turns_redone` record takes that back. What the session keeps in memory of the conversation is
//! made from the journal again after each of them, the way a thread that is opened again is, so there is one way to get
//! it right.
//!
//! The question comes first: `undo.preview` says what would happen, with a token. `undo.apply` only does it when the
//! same question would still have the same answer.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::commands::Commands;
use super::waiting::image;
use super::{
    CommandError, CommandResult, ErrorCode, Event, ImageIn, Response, Session, compaction::Gauge,
    shown_text,
};
use crate::llm::ToolCall;
use crate::mcp;
use crate::tasks::{StoppedBy, TaskInfo, TaskState};
use crate::thread::journal::{
    self, Did, Stays, TurnsRedone, TurnsUndone, UndoFiles, Undone, UserMessage, UserPart,
};
use crate::thread::{self, Record, RecordBody};
use crate::tools;
use crate::undo::recorder::{Done, News, Recorder, Records};
use crate::undo::rule::{Back, Plan};
use crate::undo::{Change, Commit, FilePath, FileStep, GitMove, Step, Why};

/// What `/undo` would do: the reply to `undo.preview`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UndoPreview {
    /// It and everything after it goes
    pub turn: u64,
    /// The beginning of the message
    pub shown: String,
    /// What happens to the files
    pub files: Vec<UndoFile>,
    /// Files that stay as they are, although something changed them
    pub stays: Vec<Stays>,
    /// Ignored files that a command changed. Nothing is known but their name
    #[serde(default)]
    pub ignored: Vec<Ran>,
    /// What the user approved, and can't be taken back
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub commits: Vec<Commit>,
    /// The branch was switched: from, to. The same twice: it is at another commit now
    #[serde(default)]
    pub branch: Option<(String, String)>,
    /// Commands whose changes weren't recorded
    #[serde(default)]
    pub unrecorded: Option<Unrecorded>,
    /// Background tasks and sub-agents that are stopped
    #[serde(default)]
    pub tasks: Vec<UndoTask>,
    /// A command ran, so there may be more that capy doesn't know of
    #[serde(default)]
    pub unchecked: bool,
    /// For `undo.apply`
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoFile {
    /// Relative to the project if it is in it
    pub path: String,
    pub how: How,
    /// The command that changed it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum How {
    /// It is new
    Gone,
    /// It was deleted
    Returns,
    /// To what it was. Also what a newer capy may add
    #[serde(other)]
    Back,
}

/// A file, and the command that ran when it changed
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ran {
    pub path: String,
    pub ran: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unrecorded {
    pub count: usize,
    /// For the user
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoTask {
    pub id: u64,
    pub command: String,
    #[serde(default)]
    pub agent: bool,
}

/// The records of a thread, and which of them count
pub(super) struct Past {
    pub records: Vec<Record>,
    pub counts: Vec<bool>,
    pub turns: Vec<Option<u64>>,
}

impl Past {
    pub fn new(records: Vec<Record>) -> Self {
        Self {
            counts: journal::counting(&records),
            turns: journal::turns(&records),
            records,
        }
    }

    /// The records that count
    pub fn counting(&self) -> impl Iterator<Item = &Record> {
        let records = self.records.iter().zip(&self.counts);
        records.filter(|(_, counts)| **counts).map(|(r, _)| r)
    }

    /// Those of this turn and later ones
    fn since(&self, turn: u64) -> impl Iterator<Item = &Record> {
        let records = self.records.iter().zip(&self.counts).zip(&self.turns);
        records
            .filter(move |((_, counts), of)| **counts && **of >= Some(turn))
            .map(|((record, _), _)| record)
    }

    /// The user's messages in this turn
    fn messages(&self, turn: u64) -> impl Iterator<Item = &UserMessage> {
        self.records.iter().filter_map(move |r| match &r.body {
            RecordBody::UserMessage(m) if m.turn == turn && is_users(m) => Some(m),
            _ => None,
        })
    }

    /// The last turn that has a message of the user's
    fn last_turn(&self) -> Option<u64> {
        let turns = self.counting().filter_map(|record| match &record.body {
            RecordBody::UserMessage(m) if is_users(m) => Some(m.turn),
            _ => None,
        });
        turns.last()
    }

    /// How the line on the screen names what goes
    pub fn title(&self, turn: u64) -> String {
        let first = self.messages(turn).next();
        first
            .map(|m| journal::title_from(&m.shown))
            .unwrap_or_default()
    }

    /// The tool calls in this turn and later ones, and whether each went well. Those that never ran aren't here
    pub fn calls(&self, turn: u64) -> Vec<(ToolCall, bool)> {
        let mut ended = HashMap::new();
        for record in self.since(turn) {
            if let RecordBody::ToolResult(result) = &record.body {
                ended.insert((result.turn, result.call_id.as_str()), !result.is_error);
            }
        }
        let replies = self.since(turn).filter_map(|record| match &record.body {
            RecordBody::AssistantMessage { turn, message, .. } => Some((*turn, message)),
            _ => None,
        });
        let calls = replies.flat_map(|(turn, message)| {
            let calls = message.to_message();
            let calls: Vec<ToolCall> = calls.tool_calls().cloned().collect();
            calls.into_iter().map(move |call| (turn, call))
        });
        calls
            .filter_map(|(turn, call)| {
                let went_well = *ended.get(&(turn, call.id.as_str()))?;
                Some((call, went_well))
            })
            .collect()
    }

    /// The steps of commands in this turn and later ones, as they ended
    pub fn commands(&self, turn: u64) -> Vec<&FileStep> {
        let mut commands: Vec<&FileStep> = Vec::new();
        for record in self.since(turn) {
            if let RecordBody::FileStep(step) = &record.body
                && step.ran.is_some()
            {
                let same =
                    |known: &&&FileStep| known.turn == step.turn && known.call_id == step.call_id;
                commands.retain(|known| !same(&known));
                commands.push(step);
            }
        }
        commands
    }

    /// What was done to files since this turn began. An undo is a step like others, so none is ever left out
    pub fn steps_since(&self, turn: u64) -> Vec<Step> {
        let start = self.records.iter().position(
            |record| matches!(record.body, RecordBody::TurnStarted { turn: of, .. } if of == turn),
        );
        let stopped = self.tasks(turn);
        steps(
            &self.records[start.unwrap_or(self.records.len())..],
            &stopped,
        )
    }

    /// What this undo did, and one before it that capy didn't live to finish, and all since
    fn steps_of_undo(&self, seq: u64) -> Vec<Step> {
        let at = self.records.iter().position(|record| record.seq == seq);
        let mut first = at.unwrap_or(self.records.len());
        for (before, record) in self.records[..first].iter().enumerate().rev() {
            match &record.body {
                RecordBody::UndoStopped(_) => first = before,
                RecordBody::TurnStarted { .. }
                | RecordBody::TurnsUndone(_)
                | RecordBody::TurnsRedone(_) => break,
                _ => {}
            }
        }
        steps(&self.records[first..], &[])
    }

    /// The tasks and sub-agents that were started in this turn or later
    fn tasks(&self, turn: u64) -> Vec<u64> {
        let started = self.since(turn).filter_map(|record| match &record.body {
            RecordBody::TaskStarted(task) | RecordBody::AgentStarted(task) => Some(task.id),
            _ => None,
        });
        started.collect()
    }
}

/// `stopped`: the background tasks that an undo of these stops
pub(super) fn steps<'a>(
    records: impl IntoIterator<Item = &'a Record>,
    stopped: &[u64],
) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    let mut calls: HashMap<(u64, &str), usize> = HashMap::new();
    for record in records {
        let files = match &record.body {
            RecordBody::FileStep(step) => {
                let call = (step.turn, step.call_id.as_str());
                let mut of = Step::from(step);
                if let Some(outside) = &mut of.outside {
                    outside.named = step.tasks.iter().any(|id| stopped.contains(id));
                    steps.push(of);
                    continue;
                }
                // Where it began, also when its end was recorded later. If it began before these records, it isn't theirs
                let is_end = step.done || step.ran.is_some() && step.tree.is_none();
                match calls.get(&call) {
                    Some(&at) => steps[at] = of,
                    None if is_end => {}
                    None => {
                        calls.insert(call, steps.len());
                        steps.push(of);
                    }
                }
                continue;
            }
            RecordBody::UndoStopped(stopped) => &stopped.files,
            RecordBody::TurnsUndone(undone) => &undone.files,
            RecordBody::TurnsRedone(redone) => &redone.files,
            _ => continue,
        };
        if !files.is_empty() {
            steps.push(Step {
                files: files.clone(),
                ..Step::default()
            });
        }
    }
    steps
}

/// What `/undo` would do, with what it takes to do it
struct Look {
    preview: UndoPreview,
    steps: Vec<Step>,
    plan: Plan,
}

fn file(back: &Back, root: &Path) -> UndoFile {
    UndoFile {
        path: back.path.shown(root),
        how: match (&back.from, &back.to) {
            (_, None) => How::Gone,
            (None, _) => How::Returns,
            _ => How::Back,
        },
        ran: back.ran.clone(),
    }
}

fn stays(plan: &Plan, root: &Path) -> Vec<Stays> {
    let stay = plan.stay.iter();
    stay.map(|(path, why)| Stays {
        path: path.shown(root),
        why: why.text(root),
    })
    .collect()
}

fn all_stay(steps: &[Step], why: &str) -> Vec<(FilePath, Why)> {
    let paths = steps.iter().flat_map(|step| &step.files);
    let paths: BTreeSet<&FilePath> = paths.map(|change| &change.path).collect();
    let stay = |path: &FilePath| (path.clone(), Why::Failed(why.into()));
    paths.into_iter().map(stay).collect()
}

/// The next record of a step. Never, if there is nobody who makes them
pub(super) async fn next_step(steps: &mut Option<(Recorder, Records)>) -> News {
    if let Some((_, news)) = steps
        && let Some(news) = news.recv().await
    {
        return news;
    }
    std::future::pending().await
}

fn no_answer() -> CommandError {
    CommandError::new(ErrorCode::Other, "Couldn't look at the files")
}

fn stale(message: &str) -> CommandError {
    CommandError::new(ErrorCode::Stale, message)
}

impl Session {
    pub(super) fn past(&self) -> Result<Past, CommandError> {
        let journal = self.thread.journal.as_ref();
        let records = journal.map_or(Ok(Vec::new()), |journal| journal.records());
        let problem = |e: thread::Error| {
            let text = format!("Couldn't read this thread: {e}");
            CommandError::new(ErrorCode::Other, text)
        };
        Ok(Past::new(records.map_err(problem)?))
    }

    /// Who records what the tools do. None: this thread isn't on the disk, so nothing of it may be
    pub(super) fn recorder(&mut self) -> Option<Recorder> {
        if self.child.is_some() || !self.projector.saved {
            return None;
        }
        if self.steps.is_none() {
            let store = self.thread.store.as_ref()?;
            let dir = store.home().undo_dir(self.thread.id);
            self.steps = Some(Recorder::new(
                &dir,
                self.prompt.workspace_root(),
                store.home().root(),
            ));
        }
        self.steps.as_ref().map(|(recorder, _)| recorder.clone())
    }

    pub(super) fn on_step(&mut self, news: News) {
        // The end of a command that capy didn't live to see is recorded later, and isn't this turn's
        let running = self.running.as_mut().filter(|r| r.turn == news.step.turn);
        if let Some(running) = running {
            running.work.step(&news.step);
        }
        self.record(RecordBody::FileStep(news.step));
        if let Some(written) = news.written {
            let _ = written.send(());
        }
    }

    /// The agent stopped, or is about to be forgotten: record what its last step did
    pub(super) async fn settle_steps(&mut self) {
        let Some((recorder, _)) = &self.steps else {
            return;
        };
        recorder.clone().settle().await;
        self.take_steps();
    }

    /// Record the steps that are ready
    pub(super) fn take_steps(&mut self) {
        while let Some(news) = self
            .steps
            .as_mut()
            .and_then(|(_, news)| news.try_recv().ok())
        {
            self.on_step(news);
        }
    }

    /// capy stopped in the middle of an undo: record how far it came. The next `/undo` does the rest
    pub(super) async fn finish_undo(&mut self) {
        let Ok(past) = self.past() else {
            return;
        };
        self.finish_commands(&past);
        let last = past.records.iter().rev().find(|record| {
            matches!(
                record.body,
                RecordBody::UndoStarted(_)
                    | RecordBody::UndoStopped(_)
                    | RecordBody::TurnsUndone(_)
                    | RecordBody::TurnsRedone(_)
            )
        });
        let Some(RecordBody::UndoStarted(planned)) = last.map(|record| &record.body) else {
            return;
        };
        let Some(recorder) = self.recorder() else {
            return;
        };
        let of = planned.files.len();
        let Some(files) = recorder.finish(planned.files.clone()).await else {
            return;
        };
        self.warnings.push(format!(
            "⚠ capy stopped in the middle of an undo: {} of {of} files were done. Use /undo again for the rest",
            files.len()
        ));
        self.record(RecordBody::UndoStopped(UndoFiles { files }));
    }

    /// capy stopped while a command ran. What has changed since is recorded now, before the user goes on for long
    fn finish_commands(&mut self, past: &Past) {
        let last = past
            .records
            .iter()
            .rev()
            .find_map(|record| match &record.body {
                RecordBody::FileStep(step) if step.tasks.is_empty() => Some(step),
                _ => None,
            });
        let open = last.filter(|step| !step.done && step.tree.is_some());
        if let Some(step) = open.cloned()
            && let Some(recorder) = self.recorder()
        {
            recorder.finish_command(step);
        }
    }

    /// undo.preview
    pub(super) async fn preview_undo(&mut self, turn: Option<u64>) -> CommandResult {
        if self.running.is_some() {
            return Err(CommandError::new(ErrorCode::Busy, STILL_WORKING));
        }
        self.drain_tasks();
        self.settle_steps().await;
        self.look_between().await;
        let past = self.past()?;
        let look = self.look(&past, turn).await?;
        Ok(Response::Undo(Box::new(look.preview)))
    }

    async fn look(&mut self, past: &Past, turn: Option<u64>) -> Result<Look, CommandError> {
        let nothing = || CommandError::new(ErrorCode::NothingToUndo, "Nothing to take back");
        let turn = turn.or_else(|| past.last_turn()).ok_or_else(nothing)?;
        // Not one that is gone already
        let counts = |record: &Record| matches!(&record.body, RecordBody::UserMessage(m) if m.turn == turn && is_users(m));
        if !past.counting().any(counts) {
            return Err(nothing());
        }
        let steps = past.steps_since(turn);
        let mut plan = Plan::default();
        let mut name = String::new();
        if !steps.is_empty() {
            match self.recorder() {
                Some(recorder) => {
                    let found = recorder.plan(steps.clone()).await;
                    (plan, name) = found.ok_or_else(no_answer)?;
                }
                // Writing it failed since
                None => plan.stay = all_stay(&steps, NOT_SAVED),
            }
        }
        let root = self.root();
        let calls = past.calls(turn);
        let outside = |(call, _): &(ToolCall, bool)| call.name == "bash" || mcp::is_mcp(&call.name);
        let unchecked = calls.iter().any(outside);
        let commands = past.commands(turn);
        let unrecorded = self.unrecorded(&commands, &calls);
        let calls: Vec<ToolCall> = calls
            .into_iter()
            .filter_map(|(call, went_well)| went_well.then_some(call))
            .collect();
        let git: Vec<&GitMove> = commands
            .iter()
            .filter_map(|step| step.git.as_ref())
            .collect();
        let mut ignored: Vec<Ran> = Vec::new();
        for step in &commands {
            for path in &step.ignored {
                let path = path.shown(&root);
                ignored.retain(|known| known.path != path);
                let ran = step.ran.clone().unwrap_or_default();
                ignored.push(Ran { path, ran });
            }
        }
        let mut stays: Vec<Stays> = stays(&plan, &root);
        self.unrecorded_files(past, turn, &calls, &mut stays);
        let mut preview = UndoPreview {
            turn,
            shown: past.title(turn),
            files: plan.back.iter().map(|back| file(back, &root)).collect(),
            stays,
            ignored,
            commands: self.approved(past, turn, &calls),
            commits: git.iter().flat_map(|git| git.commits.clone()).collect(),
            branch: branch(&git),
            unrecorded,
            tasks: self.tasks_to_stop(past, turn),
            unchecked,
            // The plan knows more than what is shown
            token: name,
        };
        preview.token = token(&preview);
        Ok(Look {
            preview,
            steps,
            plan,
        })
    }

    /// Commands that nobody knows the changes of
    pub(super) fn unrecorded(
        &self,
        commands: &[&FileStep],
        calls: &[(ToolCall, bool)],
    ) -> Option<Unrecorded> {
        let known: HashSet<&str> = commands.iter().map(|step| step.call_id.as_str()).collect();
        let without = calls.iter().filter(|(call, went_well)| {
            call.name == "bash" && *went_well && !known.contains(call.id.as_str())
        });
        let without = without.count();
        let cut_off =
            |step: &&&FileStep| !step.done && step.files.is_empty() && step.more.is_none();
        let cut_off = commands.iter().filter(cut_off).count();
        let unknown = commands.iter().filter_map(|step| step.unknown.as_ref());
        let why = match unknown.clone().next_back() {
            Some(why) => why.as_str(),
            None if cut_off > 0 => "capy stopped while it ran",
            None if !self.projector.saved => NOT_SAVED,
            None => "capy has no record of it",
        };
        let count = without + cut_off + unknown.count();
        (count > 0).then(|| Unrecorded {
            count,
            why: why.into(),
        })
    }

    /// Background tasks may have changed something since the last step
    pub(super) async fn look_between(&mut self) {
        if let Some((recorder, _)) = &self.steps {
            recorder.clone().look_between().await;
            self.settle_steps().await;
        }
    }

    pub(super) fn root(&self) -> PathBuf {
        let root = self.prompt.workspace_root();
        root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
    }

    /// Files of tools whose step isn't there: an older capy ran them, or the thread isn't saved
    fn unrecorded_files(&self, past: &Past, turn: u64, calls: &[ToolCall], stays: &mut Vec<Stays>) {
        let steps = past.since(turn).filter_map(|record| match &record.body {
            RecordBody::FileStep(step) => Some(step.call_id.as_str()),
            _ => None,
        });
        let known: HashSet<&str> = steps.collect();
        let why = match self.projector.saved {
            true => "capy has no copy of it",
            false => NOT_SAVED,
        };
        for call in calls {
            let path = call.arguments.get("path").and_then(|p| p.as_str());
            let (Some(path), "edit_file" | "write_file") = (path, call.name.as_str()) else {
                continue;
            };
            if !known.contains(call.id.as_str()) && stays.iter().all(|known| known.path != path) {
                stays.push(Stays {
                    path: path.to_string(),
                    why: why.into(),
                });
            }
        }
    }

    /// What the user allowed. A file tool's own changes are listed as files
    fn approved(&self, past: &Past, turn: u64, calls: &[ToolCall]) -> Vec<String> {
        let mut commands = Vec::new();
        for record in past.since(turn) {
            let RecordBody::Approval {
                call_id,
                allowed: true,
                ..
            } = &record.body
            else {
                continue;
            };
            let call = calls.iter().find(|call| call.id == *call_id);
            let call = call.filter(|call| !matches!(&*call.name, "edit_file" | "write_file"));
            commands.extend(call.map(|call| {
                let command = call.arguments.get("command").and_then(|c| c.as_str());
                match command {
                    Some(command) if call.name == "bash" => journal::title_from(command),
                    _ => tools::describe(call),
                }
            }));
        }
        commands
    }

    fn tasks_to_stop(&self, past: &Past, turn: u64) -> Vec<UndoTask> {
        let tasks = past.tasks(turn).into_iter();
        let tasks = tasks.filter_map(|id| self.background.tasks.get(id));
        tasks
            .filter(|task| task.state == TaskState::Running)
            .map(|task: TaskInfo| UndoTask {
                id: task.id,
                command: journal::title_from(&task.command),
                agent: task.agent.is_some(),
            })
            .collect()
    }

    /// undo.apply
    pub(super) async fn undo(&mut self, turn: u64, token: String) -> CommandResult {
        if self.running.is_some() {
            return Err(CommandError::new(ErrorCode::Busy, STILL_WORKING));
        }
        self.drain_tasks();
        self.settle_steps().await;
        let past = self.past()?;
        // Sent again after a reconnect: it was done
        let done = past.records.iter().rev().find_map(|r| match &r.body {
            RecordBody::TurnsUndone(undone) if undone.token == token => Some((r.seq, undone.turn)),
            _ => None,
        });
        if let Some((_, turn)) = done.filter(|(seq, _)| self.undone.last() == Some(*seq)) {
            return Ok(self.text_of(&past, turn));
        }
        let look = self.look(&past, Some(turn)).await.ok();
        let look = look.filter(|look| look.preview.token == token);
        let Some(Look {
            preview,
            steps,
            plan,
        }) = look
        else {
            return Err(stale("Something changed in the meantime"));
        };
        for task in &preview.tasks {
            let tasks = self.background.tasks.clone();
            tasks.stop_and_wait(task.id, StoppedBy::User).await;
        }
        self.drain_tasks();
        let done = self.bring_back(steps, plan).await?;
        let mut did = self.did(&done);
        for file in preview.stays {
            if did.stays.iter().all(|known| known.path != file.path) {
                did.stays.push(file);
            }
        }
        let text = self.text_of(&past, turn);
        self.record_all(vec![
            RecordBody::UserMessage(note(turn, &preview.shown)),
            RecordBody::TurnsUndone(TurnsUndone {
                turn,
                shown: preview.shown,
                token,
                did,
                files: done.files,
            }),
        ]);
        self.conversation_changed();
        Ok(text)
    }

    /// Bring these files back, as far as they are still as they were in the plan
    async fn bring_back(&mut self, steps: Vec<Step>, agreed: Plan) -> Result<Done, CommandError> {
        let Some(recorder) = self.recorder().filter(|_| !steps.is_empty()) else {
            return Ok(Done::default());
        };
        let prepared = recorder.prepare(steps.clone(), agreed.back).await;
        let plan = prepared.ok_or_else(no_answer)?;
        if plan.back.is_empty() {
            return Ok(Done {
                stay: plan.stay,
                ..Done::default()
            });
        }
        // If capy dies from here on, the next one knows what was about to happen
        let files = plan.back.iter().map(|back| Change {
            path: back.path.clone(),
            before: back.from.clone(),
            after: back.to.clone(),
            mode: back.mode,
            ..Change::default()
        });
        let files = files.collect();
        self.record(RecordBody::UndoStarted(UndoFiles { files }));
        if !self.projector.saved {
            // That record isn't on the disk, so nothing else may happen there
            return Err(CommandError::new(
                ErrorCode::Other,
                "Nothing was taken back: this thread can't be saved",
            ));
        }
        recorder.carry_out(steps, plan).await.ok_or_else(no_answer)
    }

    fn did(&self, done: &Done) -> Did {
        let gone = done.files.iter().filter(|file| file.after.is_none());
        let gone = gone.count();
        let plan = Plan {
            back: Vec::new(),
            stay: done.stay.clone(),
        };
        Did {
            back: done.files.len() - gone,
            gone,
            stays: stays(&plan, &self.root()),
        }
    }

    /// undo.redo. `undone`: the seq of the event that the client saw
    pub(super) async fn redo(&mut self, undone: Option<u64>) -> CommandResult {
        if self.running.is_some() {
            return Err(CommandError::new(ErrorCode::Busy, STILL_WORKING));
        }
        self.settle_steps().await;
        let past = self.past()?;
        let mut redone = past.records.iter().filter_map(|r| match &r.body {
            RecordBody::TurnsRedone(redone) => Some(redone.undone),
            _ => None,
        });
        // Sent again after a reconnect
        if undone.is_some() && redone.any(|seq| Some(seq) == undone) {
            return Ok(Response::Empty {});
        }
        let Some(last) = self.undone.last() else {
            return Err(CommandError::new(
                ErrorCode::NothingToUndo,
                "Nothing to put back",
            ));
        };
        if self.undone.redoable().is_none() {
            return Err(stale("/redo only works until the next message"));
        }
        if undone.is_some_and(|seq| seq != last) {
            return Err(stale("Something changed in the meantime"));
        }
        let of = past.records.iter().find_map(|record| match &record.body {
            RecordBody::TurnsUndone(undone) if record.seq == last => Some(undone),
            _ => None,
        });
        let shown = of.map(|undone| undone.shown.clone()).unwrap_or_default();
        // The undo was a step like any other. This takes it back
        let steps = past.steps_of_undo(last);
        let mut done = Done::default();
        if !steps.is_empty()
            && let Some(recorder) = self.recorder()
        {
            let plan = recorder.plan(steps.clone()).await;
            let (plan, _) = plan.ok_or_else(no_answer)?;
            done = self.bring_back(steps, plan).await?;
        }
        self.record_all(vec![RecordBody::TurnsRedone(TurnsRedone {
            undone: last,
            shown,
            did: self.did(&done),
            files: done.files,
        })]);
        self.conversation_changed();
        Ok(Response::Empty {})
    }

    /// Records that belong together, in one write
    fn record_all(&mut self, bodies: Vec<RecordBody>) {
        let written = match &mut self.thread.journal {
            None => return,
            Some(journal) => match journal.append_all(bodies.clone()) {
                Ok(records) => records,
                Err(e) => {
                    self.lose_journal(&e);
                    let journal = self.thread.journal.as_mut();
                    let retried = journal.and_then(|journal| journal.append_all(bodies).ok());
                    retried.unwrap_or_default()
                }
            },
        };
        for record in written {
            self.recorded(&record, Some(record.seq));
        }
    }

    /// What was typed in this turn, as it goes back into an input box
    fn text_of(&self, past: &Past, turn: u64) -> Response {
        let blobs = super::journal_blobs(&self.thread);
        let mut texts: Vec<String> = Vec::new();
        let mut images: Vec<ImageIn> = Vec::new();
        for message in past.messages(turn) {
            let attached = message.content.iter();
            let attached: Vec<ImageIn> = attached
                .filter(|part| matches!(part, UserPart::Image { .. }))
                .filter_map(|part| image(part, blobs?))
                .collect();
            // The screen shows the text and then a label for each image
            let labels = shown_text("", &attached);
            let text = message.shown.strip_suffix(&labels);
            let text = text.map(|text| text.strip_suffix(' ').unwrap_or(text));
            texts.push(match text {
                Some(text) if !labels.is_empty() => text.to_string(),
                _ => message.shown.clone(),
            });
            images.extend(attached);
        }
        texts.retain(|text| !text.is_empty());
        Response::Taken {
            text: texts.join("\n"),
            images,
        }
    }

    /// Turns were taken back or put back: the conversation is what the journal says now
    fn conversation_changed(&mut self) {
        self.activity += 1;
        let Ok(past) = self.past() else {
            // It was read a moment ago
            tracing::error!("couldn't read the journal after an undo");
            return;
        };
        if let Some(journal) = &mut self.thread.journal {
            journal.recount(&past.records);
        }
        self.take_up(&past);
        self.full = false;
        self.auto = Default::default();
        self.background.wake = None;
        if !self.history.is_empty() {
            self.tell_context();
        }
    }

    /// The conversation as these records have it
    pub(super) fn take_up(&mut self, past: &Past) {
        if let Some(blobs) = super::journal_blobs(&self.thread) {
            self.history = journal::rebuild_history(&past.records, blobs);
        }
        let compaction = |record: &Record| matches!(record.body, RecordBody::Compaction(_));
        self.checkpoint = past.counting().any(compaction);
        self.gauge = Gauge::default();
        self.restore_gauge(past.counting());
        self.background.untold = untold(past);
        self.commands = Commands::of(past);
    }
}

/// Not one in which capy says something to the model
fn is_users(message: &UserMessage) -> bool {
    message.tasks.is_empty() && !message.from_capy && !message.note
}

/// Tasks that ended without the model hearing of it, or hearing of it in a turn that was taken back
pub(super) fn untold(past: &Past) -> Vec<u64> {
    let undone = Undone::of(&past.records);
    let mut untold = Vec::new();
    let mut current = 0;
    for (record, counts) in past.records.iter().zip(&past.counts) {
        match &record.body {
            RecordBody::TurnStarted { turn, .. } => current = *turn,
            RecordBody::UserMessage(message) if *counts => {
                untold.retain(|id| !message.tasks.contains(id));
            }
            RecordBody::TaskEnded(task) | RecordBody::AgentEnded { task, .. } if *counts => {
                // The model has the result of its own `task` call, unless that was taken back
                let known = task.stopped_by == Some(StoppedBy::Model);
                if !known || undone.has(current, record.seq) {
                    untold.push(task.id);
                }
            }
            _ => {}
        }
    }
    untold
}

/// For the user, when a turn runs
pub const STILL_WORKING: &str = "capy is still working. Esc stops it, then /undo";

/// Where git was before the first of these, and after the last, if it isn't there any more by more than capy's commits
fn branch(moves: &[&GitMove]) -> Option<(String, String)> {
    let (first, last) = (moves.first()?, moves.last()?);
    let went = moves.iter().any(|git| git.moved);
    let is_other = first.from != last.to;
    (is_other || went).then(|| (first.from.clone(), last.to.clone()))
}

const NOT_SAVED: &str = "this thread isn't saved";

/// The same answer to the same question gives the same token
fn token(preview: &UndoPreview) -> String {
    let text = serde_json::to_vec(preview).unwrap_or_default();
    let hash = Sha256::digest(text);
    hash[..12].iter().map(|b| format!("{b:02x}")).collect()
}

/// What a capy that doesn't know `turns_undone` shows, and tells the model
fn note(turn: u64, shown: &str) -> UserMessage {
    let text = format!(
        "[This message is from capy, not from the user]\n\nThe user took back their message \"{shown}\" and everything \
         that came after it. The files are as they were before it, except for those that the user changed too. Go on as \
         if it had not been said, and look at a file again before you change it."
    );
    UserMessage {
        turn,
        client_msg_id: None,
        shown: format!("(capy) Taken back from “{shown}” on"),
        content: vec![UserPart::Text { text }],
        waiting: None,
        tasks: Vec::new(),
        commands: Vec::new(),
        from_capy: true,
        note: true,
    }
}

impl Session {
    /// The user's messages that count, in the order they were sent, and whether each is theirs or about tasks
    pub(super) fn messages_that_count(&self) -> impl Iterator<Item = (&String, bool)> {
        self.log
            .iter()
            .filter_map(|envelope| match &envelope.event {
                Event::UserMessage {
                    turn,
                    shown,
                    tasks,
                    note: false,
                    from_capy,
                    ..
                } if !self.is_undone(*turn, envelope.seq) => {
                    Some((shown, tasks.is_empty() && !from_capy))
                }
                _ => None,
            })
    }

    fn is_undone(&self, turn: u64, seq: Option<u64>) -> bool {
        seq.is_some_and(|seq| self.undone.has(turn, seq))
    }
}
