//! `/diff` (docs/design/production.md, section 7): what changed since before the last turn that changed something, or
//! in the whole thread. It is made when asked for, also while a reply runs. The session only finds the steps: reading
//! and comparing the files goes on without it.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::undo::{Past, Unrecorded, steps};
use super::{CommandError, CommandResult, ErrorCode, Response, Session};
use crate::thread::{Record, RecordBody};
use crate::undo::Step;
use crate::undo::changes::changed;
use crate::undo::diff::{DiffFile, diff};
use crate::undo::recorder::patience;

/// The longest that comparing may take. What isn't compared then is only named
const LIMIT: Duration = Duration::from_secs(5);

/// How long a running turn may stand still for the end of its last step
const CATCH_UP: Duration = Duration::from_secs(1);

/// The reply to `diff.get`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Diff {
    /// The beginning of the message before which it begins. None: it is about the whole thread
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// Empty: everything is again what it was
    pub files: Vec<DiffFile>,
    /// So many files that they aren't even named
    #[serde(default, skip_serializing_if = "is_zero")]
    pub more: usize,
    /// Commands whose changes aren't in here
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unrecorded: Option<Unrecorded>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// Its answer comes later
pub(super) type Later = std::pin::Pin<Box<dyn Future<Output = CommandResult> + Send>>;

impl Past {
    /// The last turn that changed files and still counts. If there is none, one while whose background tasks files
    /// changed
    fn last_with_changes(&self) -> Option<u64> {
        let mut turns: BTreeMap<u64, Vec<&Record>> = BTreeMap::new();
        for record in self.counting() {
            if let RecordBody::FileStep(step) = &record.body {
                turns.entry(step.turn).or_default().push(record);
            }
        }
        let steps = |records: &Vec<&Record>| steps(records.iter().copied(), &[]);
        let turns: Vec<(u64, Vec<Step>)> = turns.iter().map(|(t, r)| (*t, steps(r))).collect();
        let is_outside = |step: &Step| step.outside.is_some() && !step.files.is_empty();
        let own = turns.iter().rev().find(|(_, steps)| changed(steps));
        let other = || {
            let mut turns = turns.iter().rev();
            turns.find(|(_, steps)| steps.iter().any(is_outside))
        };
        own.or_else(other).map(|(turn, _)| *turn)
    }
}

impl Session {
    /// `all`: from the start of the thread
    pub(super) async fn diff(&mut self, all: bool) -> Result<Later, CommandError> {
        if self.running.is_none() {
            self.drain_tasks();
            self.settle_steps().await;
            self.look_between().await;
        } else if let Some((recorder, _)) = &self.steps {
            // Not until the command that runs has ended: nobody knows yet what it changes
            let recorder = recorder.clone();
            let _ = tokio::time::timeout(patience(CATCH_UP), recorder.catch_up()).await;
            self.take_steps();
        }
        let past = self.past()?;
        let Some(turn) = past.last_with_changes() else {
            return Err(self.nothing_changed(&past));
        };
        let (from, steps) = match all {
            true => (0, steps(&past.records, &[])),
            false => (turn, past.steps_since(turn)),
        };
        let no_answer = || CommandError::new(ErrorCode::Other, "Couldn't look at the files");
        let recorder = self.recorder().ok_or_else(|| self.nothing_changed(&past))?;
        let since = (!all).then(|| past.title(turn));
        let unrecorded = self.unrecorded_since(&past, from);
        let root = self.root();
        Ok(Box::pin(async move {
            let (steps, contents) = recorder.whole(steps).await.ok_or_else(no_answer)?;
            // The recorder goes on meanwhile: a command that begins waits for it
            let compared = tokio::task::spawn_blocking(move || {
                diff(&steps, &contents, &root, Instant::now() + patience(LIMIT))
            });
            let (files, more) = compared.await.map_err(|_| no_answer())?;
            Ok(Response::Diff {
                diff: Box::new(Diff {
                    since,
                    files,
                    more,
                    unrecorded,
                }),
            })
        }))
    }

    /// Commands since this turn of which nobody knows what they changed
    fn unrecorded_since(&self, past: &Past, turn: u64) -> Option<Unrecorded> {
        self.unrecorded(&past.commands(turn), &past.calls(turn))
    }

    fn nothing_changed(&self, past: &Past) -> CommandError {
        let text = match self.unrecorded_since(past, 0) {
            Some(Unrecorded { why, .. }) => format!("Can't show what changed: {why}"),
            None => "Nothing changed in this thread yet".into(),
        };
        CommandError::new(ErrorCode::Other, text)
    }
}
