//! Who makes the records: a thread for each thread of capy's that is saved. All it does is done in order, so a step can
//! only begin when the end of the one before is recorded.
//!
//! The session gets the records through [`Records`] and writes them into the journal. Nothing here waits for the
//! session, and nobody waits here for long: a step that can't be recorded in time runs without a record.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};

use super::contents::{Contents, Piece, pieces};
use super::rule::{self, Back, Plan};
use super::{Change, FilePath, FileStep, State, Step, Why, disk};

/// The longest a tool waits for its step to begin
const BEGIN: Duration = Duration::from_secs(5);
/// How long the end of a turn waits for the steps that are still open
const SETTLE: Duration = Duration::from_secs(5);

/// A record for the journal
pub struct News {
    pub step: FileStep,
    /// Told once it is written. The step begins then
    pub written: Option<oneshot::Sender<()>>,
}

pub type Records = mpsc::UnboundedReceiver<News>;

type Job = Box<dyn FnOnce(&mut Worker) + Send>;

/// The recorder of a thread. A clone is another handle on the same one
#[derive(Clone)]
pub struct Recorder {
    jobs: std::sync::mpsc::Sender<Job>,
    news: mpsc::UnboundedSender<News>,
    /// Steps that began and whose end isn't recorded
    open: Arc<watch::Sender<usize>>,
}

/// The recorder for one turn, for the tools
#[derive(Clone)]
pub struct Steps {
    pub recorder: Recorder,
    pub turn: u64,
}

/// A step that began. Its end is recorded when this is dropped
pub struct Open {
    recorder: Recorder,
    step: FileStep,
}

impl Recorder {
    /// `dir`: `threads/<id>/undo`. `root`: the project
    pub fn new(dir: &Path, root: &Path) -> (Self, Records) {
        let (jobs, queue) = std::sync::mpsc::channel::<Job>();
        let (news, records) = mpsc::unbounded_channel();
        let mut worker = Worker {
            contents: Contents::new(dir.join("files")),
            root: root.canonicalize().unwrap_or_else(|_| root.to_path_buf()),
        };
        let work = move || {
            for job in queue {
                job(&mut worker);
            }
        };
        let started = std::thread::Builder::new().name("undo".into()).spawn(work);
        if let Err(e) = started {
            // Every question gets no answer then, like from one that is too slow
            tracing::warn!("files aren't recorded for /undo: {e}");
        }
        let recorder = Self {
            jobs,
            news,
            open: Arc::default(),
        };
        (recorder, records)
    }

    async fn ask<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Worker) -> T + Send + 'static,
    ) -> Option<T> {
        let (reply, answer) = oneshot::channel();
        let job = move |worker: &mut Worker| {
            let _ = reply.send(work(worker));
        };
        self.jobs.send(Box::new(job)).ok()?;
        answer.await.ok()
    }

    /// Wait until the end of every step is recorded, but not forever
    pub async fn settle(&self) {
        let mut open = self.open.subscribe();
        let all = open.wait_for(|open| *open == 0);
        if tokio::time::timeout(SETTLE, all).await.is_err() {
            tracing::warn!("a step for /undo has no end yet");
        }
    }

    /// What would go back
    pub async fn plan(&self, steps: Vec<Step>) -> Option<(Plan, String)> {
        self.ask(move |worker| worker.plan(&steps)).await
    }

    /// Get ready to bring back what was agreed. What isn't any more as it was then stays. Nothing is touched yet, but
    /// everything that `/redo` needs is on the disk
    pub async fn prepare(&self, steps: Vec<Step>, agreed: Vec<Back>) -> Option<Plan> {
        self.ask(move |worker| worker.prepare(&steps, &agreed))
            .await
    }

    /// Do it
    pub async fn carry_out(&self, steps: Vec<Step>, plan: Plan) -> Option<Done> {
        self.ask(move |worker| worker.carry_out(&steps, plan)).await
    }

    /// Look what an undo did that capy didn't live to record
    pub async fn finish(&self, planned: Vec<Change>) -> Option<Vec<Change>> {
        self.ask(move |worker| worker.finish(planned)).await
    }
}

impl Steps {
    /// A file tool is about to write here. None: it can't be recorded, and the tool goes on
    pub async fn begin_file(&self, call_id: &str, path: &str) -> Option<Open> {
        let path = PathBuf::from(path);
        let (turn, call_id) = (self.turn, call_id.to_string());
        let begin = self.recorder.ask(move |worker| {
            let path = disk::resolve(&path)?;
            let (before, mode) = worker.keep(&path);
            Some(FileStep {
                turn,
                call_id,
                done: false,
                files: vec![Change {
                    path,
                    before,
                    after: None,
                    mode,
                }],
            })
        });
        let step = tokio::time::timeout(BEGIN, begin).await.ok()???;
        self.begin(step).await
    }

    async fn begin(&self, step: FileStep) -> Option<Open> {
        let (written, is_written) = oneshot::channel();
        let news = News {
            step: step.clone(),
            written: Some(written),
        };
        self.recorder.news.send(news).ok()?;
        is_written.await.ok()?;
        self.recorder.open.send_modify(|open| *open += 1);
        Some(Open {
            recorder: self.recorder.clone(),
            step,
        })
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let mut step = std::mem::take(&mut self.step);
        let open = self.recorder.open.clone();
        let news = self.recorder.news.clone();
        let job = move |worker: &mut Worker| {
            for change in &mut step.files {
                (change.after, _) = worker.keep(&change.path);
            }
            step.done = true;
            step.files.retain(|change| change.before != change.after);
            let _ = news.send(News {
                step,
                written: None,
            });
            open.send_modify(|open| *open -= 1);
        };
        if self.recorder.jobs.send(Box::new(job)).is_err() {
            self.recorder.open.send_modify(|open| *open -= 1);
        }
    }
}

/// What came of putting files back
#[derive(Debug, Default)]
pub struct Done {
    pub files: Vec<Change>,
    pub stay: Vec<(FilePath, Why)>,
}

struct Worker {
    contents: Contents,
    root: PathBuf,
}

/// The files for the rule, each looked at once
struct Now<'a> {
    contents: &'a Contents,
    states: HashMap<FilePath, Option<State>>,
    pieces: HashMap<String, Option<Rc<HashSet<Piece>>>>,
}

impl rule::Files for Now<'_> {
    fn now(&mut self, path: &FilePath) -> Option<State> {
        if let Some(state) = self.states.get(path) {
            return state.clone();
        }
        let found = disk::look(path);
        if let Some(found) = &found
            && let Some(id) = found.state.id()
            // Kept only if it goes. The rule can know it already
            && !self.pieces.contains_key(id)
        {
            let pieces = Rc::new(pieces(&found.content));
            self.pieces.insert(id.to_string(), Some(pieces));
        }
        let state = found.map(|found| found.state);
        self.states.insert(path.clone(), state.clone());
        state
    }

    fn pieces(&mut self, id: &str) -> Option<Rc<HashSet<Piece>>> {
        if let Some(known) = self.pieces.get(id) {
            return known.clone();
        }
        let content = self.contents.get(id).ok();
        let found = content.map(|content| Rc::new(pieces(&content)));
        self.pieces.insert(id.to_string(), found.clone());
        found
    }
}

impl Worker {
    /// What is at this path, and its rights. Its content is kept
    fn keep(&self, path: &Path) -> (Option<State>, Option<u32>) {
        let Some(found) = disk::look(path) else {
            return (None, None);
        };
        if found.state.id().is_some()
            && let Err(e) = self.contents.keep(&found.content)
        {
            // The state is right, and /undo will say that the content is gone
            tracing::warn!("couldn't keep a file for /undo: {e}");
        }
        (Some(found.state), found.mode)
    }

    fn now(&self) -> Now<'_> {
        Now {
            contents: &self.contents,
            states: HashMap::new(),
            pieces: HashMap::new(),
        }
    }

    /// The plan, and a name for it that is another one as soon as anything in it is
    fn plan(&self, steps: &[Step]) -> (Plan, String) {
        let plan = rule::plan(steps, &mut self.now());
        let name = Sha256::digest(format!("{plan:?}"));
        let name = name[..16].iter().map(|b| format!("{b:02x}")).collect();
        (plan, name)
    }

    fn prepare(&self, steps: &[Step], agreed: &[Back]) -> Plan {
        let mut now = self.now();
        let mut stay = Vec::new();
        loop {
            let plan = rule::plan_without(steps, &mut now, &stay);
            // Something changed since the question. The plan has the reason, unless the file would go back now
            let new = plan.back.iter().filter(|back| !agreed.contains(back));
            let mut more: Vec<_> = new.map(|back| (back.path.clone(), Why::Changed)).collect();
            if more.is_empty() {
                more = self.secure(&plan.back);
            }
            if more.is_empty() {
                return plan;
            }
            stay.append(&mut more);
        }
    }

    /// `/redo` needs what is there now: it has to be on the disk before the first file goes. Returns what can't be kept
    fn secure(&self, backs: &[Back]) -> Vec<(FilePath, Why)> {
        let mut problems = Vec::new();
        for back in backs {
            let found = disk::look(&back.path);
            if found.as_ref().map(|found| &found.state) != back.from.as_ref() {
                problems.push((back.path.clone(), Why::Changed));
                continue;
            }
            let Some(found) = found else {
                continue;
            };
            let kept = match found.state.id() {
                Some(id) => self.contents.keep_safe(id, &found.content),
                None => Err(std::io::Error::other("there is no copy of it")),
            };
            if let Err(e) = kept {
                problems.push((back.path.clone(), Why::Failed(disk::reason(&e))));
            }
        }
        problems
    }

    fn carry_out(&self, steps: &[Step], plan: Plan) -> Done {
        // The rule looks at the files as they were before the first one went back
        let mut before = self.now();
        for back in &plan.back {
            before.states.insert(back.path.clone(), back.from.clone());
        }
        // First what comes back, so that text is rather there twice than not at all. What is in the way of a folder has
        // to go before that
        let (gone, back): (Vec<&Back>, _) = plan.back.iter().partition(|back| back.to.is_none());
        let mut done: Vec<(&Back, Option<u32>)> = Vec::new();
        let mut stay = plan.stay;
        let mut later = Vec::new();
        for back in back {
            match self.put(back) {
                Ok(mode) => done.push((back, mode)),
                Err(Why::InTheWay) => later.push(back),
                Err(why) => stay.push((back.path.clone(), why)),
            }
        }
        for back in gone.into_iter().chain(later) {
            match self.put(back) {
                Ok(mode) => done.push((back, mode)),
                Err(why) => stay.push((back.path.clone(), why)),
            }
            if back.to.is_none() {
                disk::remove_empty_above(&back.path, &self.root);
            }
        }
        // A file that couldn't be written may have been the new place of text in one that went
        loop {
            let plan = rule::plan_without(steps, &mut before, &stay);
            let wrong = done.iter().position(|(back, _)| !plan.back.contains(back));
            let Some(at) = wrong else {
                break;
            };
            let (back, mode) = done.remove(at);
            let again = Back {
                path: back.path.clone(),
                from: back.to.clone(),
                to: back.from.clone(),
                mode,
                ran: None,
            };
            let reason = plan.stay.into_iter().find(|(path, _)| *path == back.path);
            let mut why = reason.map_or(Why::Changed, |(_, why)| why);
            if let Err(e) = self.put(&again) {
                tracing::error!("{}: couldn't be put back: {e:?}", back.path.display());
                why = Why::Failed(
                    "it went back, but text of yours may be in it only in the record".into(),
                );
            }
            stay.push((back.path.clone(), why));
        }
        stay.sort_by(|a, b| a.0.cmp(&b.0));
        let files = done.into_iter().map(|(back, mode)| Change {
            path: back.path.clone(),
            before: back.from.clone(),
            after: back.to.clone(),
            mode,
        });
        Done {
            files: files.collect(),
            stay,
        }
    }

    /// Returns the rights of the file that was there
    fn put(&self, back: &Back) -> Result<Option<u32>, Why> {
        let from = back.from.as_ref();
        let Some(state) = &back.to else {
            return disk::put(&back.path, from, None);
        };
        let content = state.id().and_then(|id| self.contents.get(id).ok());
        let content = content.ok_or(Why::RecordGone)?;
        let to = disk::Target {
            state,
            content: &content,
            mode: back.mode,
        };
        disk::put(&back.path, from, Some(&to))
    }

    fn finish(&self, planned: Vec<Change>) -> Vec<Change> {
        for change in &planned {
            let known = |state: &State| {
                let id = state.id();
                id.is_some_and(|id| self.contents.get(id).is_ok())
            };
            disk::clean(&change.path, known);
        }
        let is_done = |change: &Change| disk::state(&change.path) == change.after;
        planned.into_iter().filter(is_done).collect()
    }
}

#[cfg(test)]
#[path = "recorder_tests.rs"]
mod tests;
