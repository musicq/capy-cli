//! What a turn changed (docs/design/production.md, section 7).
//!
//! The steps that `/undo` records say it. They are kept here while the turn runs, so that its end doesn't have to read
//! the journal. The counting is done by the recorder, on its own thread.

use std::time::Instant;

use serde_json::Value;

use super::Session;
use crate::llm::{ToolCall, ToolResult};
use crate::sandbox::notes;
use crate::tasks::{TaskState, Tasks};
use crate::thread::journal::{Changes, Checked};
use crate::tools::{self, Check, Ended};
use crate::undo::changes::is_own;
use crate::undo::recorder::patience;
use crate::undo::{FileStep, Step};

/// The longest that the end of a turn waits for this
const LIMIT: std::time::Duration = std::time::Duration::from_secs(1);

/// What the running turn has done so far
#[derive(Default)]
pub(super) struct Work {
    /// In the order in which they began. Each once, with its end if that is known
    steps: Vec<FileStep>,
    calls: Vec<Call>,
}

/// A call of a tool that may change files
struct Call {
    id: String,
    /// None: it is one of the file tools
    command: Option<String>,
    /// None: it hasn't, or was stopped with the turn
    ended: Option<Ended>,
}

impl Work {
    pub fn step(&mut self, step: &FileStep) {
        // The changes between two steps have no call
        let mut known = self.steps.iter_mut();
        let known = known.find(|known| !known.done && known.call_id == step.call_id);
        match known {
            Some(known) => *known = step.clone(),
            None => self.steps.push(step.clone()),
        }
    }

    pub fn called(&mut self, call: &ToolCall) {
        let command = match call.name.as_str() {
            "edit_file" | "write_file" => None,
            "bash" => call.arguments.get("command").and_then(Value::as_str),
            _ => return,
        };
        self.calls.push(Call {
            id: call.id.clone(),
            command: command.map(str::to_string),
            ended: None,
        });
    }

    pub fn ended(&mut self, result: &ToolResult) {
        // Some servers use an id again
        let of = |call: &&mut Call| call.id == result.call_id;
        if let Some(call) = self.calls.iter_mut().rev().find(of) {
            call.ended = Some(tools::ended(result));
        }
    }

    /// Something isn't recorded, or its end isn't
    fn is_missing(&self) -> bool {
        let has_gap = |step: &FileStep| step.unknown.is_some() || !step.done;
        // The file tools go on when their step can't be recorded
        let isnt_there = |call: &Call| {
            let wrote = call.command.is_none() && call.ended == Some(Ended::Code(0));
            wrote && !self.steps.iter().any(|step| step.call_id == call.id)
        };
        self.steps.iter().any(has_gap) || self.calls.iter().any(isnt_there)
    }

    /// The last command that tests or builds something, if nothing else changed files after it. With the place of its
    /// step: it may have changed some itself, and most do where git doesn't ignore what tests leave
    fn check(&self, steps: &[Step], tasks: &Tasks) -> Option<(usize, Checked)> {
        for (at, (step, record)) in steps.iter().zip(&self.steps).enumerate().rev() {
            // None: what changed between the steps
            let of = |call: &&Call| call.id == record.call_id;
            let call = self.calls.iter().rev().find(of);
            let call = call.filter(|call| call.ended != Some(Ended::NotRun));
            let command = call.and_then(|call| Some((call, call.command.as_ref()?)));
            if let Some((call, command)) = command
                && let Some(check) = Check::of(command)
            {
                return Some((at, checked(&check, call.ended, tasks)));
            }
            let changed = |change| is_own(step, change);
            if step.files.iter().any(changed) || step.more.is_some() && step.outside.is_none() {
                return None;
            }
            let Some((_, command)) = command else {
                continue;
            };
            // It may have changed something
            if (record.unknown.is_some() || step.open) && !tools::only_reads(command) {
                return None;
            }
        }
        None
    }
}

fn checked(check: &Check, ended: Option<Ended>, tasks: &Tasks) -> Checked {
    let task = match ended {
        Some(Ended::Task(id)) => tasks.get(id),
        _ => None,
    };
    let ended = match &task {
        Some(task) => match (task.state, task.exit_code) {
            (TaskState::Finished, Some(0)) if notes::hides_failure(&task.tail) => {
                Some(Ended::Hidden)
            }
            (TaskState::Finished, Some(code)) => Some(Ended::Code(code)),
            (TaskState::Finished, None) => Some(Ended::Badly),
            _ => None,
        },
        None => ended,
    };
    Checked {
        command: check.shown.clone(),
        ok: ended.and_then(|ended| check.passed(ended)),
        running: task.is_some_and(|task| task.state == TaskState::Running),
        changed_files: false,
    }
}

/// In front of the check
pub const AFTER: &str = "after the last change: ";

/// The words of the line under the turn, for the screen and for `capy -p`
impl Changes {
    /// All of it, where there is room
    pub fn line(&self) -> String {
        let lines = self.lines_text();
        let lines = lines.map(|(added, removed)| format!("  {added} {removed}"));
        let (what, how) = self.check_text();
        let files = self.files_text() + &lines.unwrap_or_default();
        format!("{files} · {AFTER}{what}{how}{}", self.itself_text())
    }

    pub fn files_text(&self) -> String {
        let least = if self.at_least { "at least " } else { "" };
        let s = if self.files == 1 { "" } else { "s" };
        format!("{least}{} file{s} changed", self.files)
    }

    /// `+42` and `−7`. None: no file has lines, or only its rights changed
    pub fn lines_text(&self) -> Option<(String, String)> {
        let has_some = self.added + self.removed > 0;
        has_some.then(|| (format!("+{}", self.added), format!("−{}", self.removed)))
    }

    /// The check, and how it went
    pub fn check_text(&self) -> (String, &'static str) {
        let Some(check) = &self.check else {
            return ("no test or build ran".into(), "");
        };
        let how = match check.ok {
            Some(true) => " ✓",
            Some(false) => " ✗",
            None if check.running => ", running",
            None => ", result unknown",
        };
        (check.command.clone(), how)
    }

    /// After ✓ or ✗: what the check said may be about the files as they were before it changed them. Mostly empty
    pub fn itself_text(&self) -> &'static str {
        let is_so = |check: &Checked| check.changed_files && check.ok.is_some();
        match self.check.as_ref().is_some_and(is_so) {
            true => ", and changed files itself",
            false => "",
        }
    }
}

impl Session {
    /// What the running turn did, now that it ends. None: nothing that is known, or it takes too long to find out
    pub(super) async fn changes(&mut self) -> Option<Changes> {
        if self.running.as_ref()?.work.steps.is_empty() {
            return None;
        }
        let until = Instant::now() + patience(LIMIT);
        // The last step may still be looked at
        let settled = tokio::time::timeout_at(until.into(), self.settle_steps()).await;
        let recorder = self.recorder()?;
        let work = &self.running.as_ref()?.work;
        let steps: Vec<Step> = work.steps.iter().map(Step::from).collect();
        let (at, mut check) = work.check(&steps, &self.background.tasks).unzip();
        let counted = recorder.count(steps, at, until);
        let counted = tokio::time::timeout_at(until.into(), counted).await;
        let (Ok(()), Ok(count)) = (settled, counted) else {
            tracing::warn!("a turn ends without its changes: counting them takes too long");
            return None;
        };
        let (count, changed_files) = count.filter(|(count, _)| count.files > 0)?;
        if let Some(check) = &mut check {
            check.changed_files = changed_files;
        }
        Some(Changes {
            files: count.files,
            added: count.added,
            removed: count.removed,
            at_least: work.is_missing(),
            check,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_isnt_recorded_is_missing() {
        let step = |call_id: &str, done| FileStep {
            call_id: call_id.into(),
            done,
            ..FileStep::default()
        };
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "edit_file".into(),
            arguments: serde_json::Value::Null,
        };
        let result = |call_id: &str, is_error| ToolResult {
            call_id: call_id.into(),
            content: String::new(),
            is_error,
            images: Vec::new(),
        };
        let mut work = Work::default();
        work.step(&step("a", false));
        assert!(work.is_missing());
        work.step(&step("a", true));
        assert!(!work.is_missing() && work.steps.len() == 1);
        // It wrote nothing
        work.called(&call("b"));
        work.ended(&result("b", true));
        assert!(!work.is_missing());
        work.called(&call("c"));
        work.ended(&result("c", false));
        assert!(work.is_missing());
        work.step(&step("c", true));
        assert!(!work.is_missing());
        let unknown = Some("git is too slow".into());
        work.step(&FileStep {
            unknown,
            ..step("d", true)
        });
        assert!(work.is_missing());
    }
}
