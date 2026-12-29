//! What a turn changed (docs/design/production.md, section 7).
//!
//! The steps that `/undo` records say it. They are kept here while the turn runs, so that its end doesn't have to read
//! the journal. The counting is done by the recorder, on its own thread.

use std::collections::HashSet;
use std::time::Instant;

use super::Session;
use crate::llm::{ToolCall, ToolResult};
use crate::thread::journal::Changes;
use crate::undo::FileStep;
use crate::undo::recorder::patience;

/// The longest that the end of a turn waits for this
const LIMIT: std::time::Duration = patience(1);

/// What the running turn has done so far
#[derive(Default)]
pub(super) struct Work {
    /// In the order in which they began. Each once, with its end if that is known
    steps: Vec<FileStep>,
    /// Calls that write a file, and went well
    written: HashSet<String>,
    /// Those that have no result yet
    writing: HashSet<String>,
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
        if matches!(call.name.as_str(), "edit_file" | "write_file") {
            self.writing.insert(call.id.clone());
        }
    }

    pub fn ended(&mut self, result: &ToolResult) {
        if self.writing.remove(&result.call_id) && !result.is_error {
            self.written.insert(result.call_id.clone());
        }
    }

    /// Something isn't recorded, or its end isn't
    fn is_missing(&self) -> bool {
        let recorded = |id: &String| self.steps.iter().any(|step| step.call_id == *id);
        let has_gap = |step: &FileStep| step.unknown.is_some() || !step.done;
        self.steps.iter().any(has_gap) || !self.written.iter().all(recorded)
    }
}

impl Session {
    /// What the running turn did, now that it ends. None: nothing that is known, or it takes too long to find out
    pub(super) async fn changes(&mut self) -> Option<Changes> {
        if self.running.as_ref()?.work.steps.is_empty() {
            return None;
        }
        let until = Instant::now() + LIMIT;
        // The last step may still be looked at
        let settled = tokio::time::timeout_at(until.into(), self.settle_steps()).await;
        let recorder = self.recorder()?;
        let work = &self.running.as_ref()?.work;
        let count = recorder.count(work.steps.iter().map(Into::into).collect(), until);
        let counted = tokio::time::timeout_at(until.into(), count).await;
        let (Ok(()), Ok(count)) = (settled, counted) else {
            tracing::warn!("a turn ends without its changes: counting them takes too long");
            return None;
        };
        let count = count.filter(|count| count.files > 0)?;
        Some(Changes {
            files: count.files,
            added: count.added,
            removed: count.removed,
            at_least: work.is_missing(),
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
