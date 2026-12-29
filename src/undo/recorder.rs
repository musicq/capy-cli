//! Who makes the records: a thread for each thread of capy's that is saved. All it does is done in order, so a step can
//! only begin when the end of the one before is recorded.
//!
//! The session gets the records through [`Records`] and writes them into the journal. Nothing here waits for the
//! session, and nobody waits here for long: a step that can't be recorded in time runs without a record.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};

use super::commands::Commands;
use super::contents::{Contents, Piece, pieces};
use super::git::Problem;
use super::rule::{self, Back, Plan};
use super::{Change, FilePath, FileStep, State, Step, Why, changes, disk};
use crate::llm::scripted;

/// All limits of the record are this many times longer. For tests that run the binary with the scripted model
/// (docs/testing.md)
const ENV_PATIENCE: &str = "CAPY_TEST_PATIENCE";

/// A limit as it is here: tests run many at a time on a slow disk, and check what is recorded
pub fn patience(limit: Duration) -> Duration {
    static TIMES: LazyLock<u32> = LazyLock::new(|| {
        let times = std::env::var(ENV_PATIENCE).ok();
        let times = times.filter(|_| std::env::var_os(scripted::ENV).is_some());
        let usual = if cfg!(test) { 30 } else { 1 };
        times.and_then(|times| times.parse().ok()).unwrap_or(usual)
    });
    limit * *TIMES
}

/// The longest a tool waits for its step to begin
const BEGIN: Duration = Duration::from_secs(5);
/// How long an undo, or the end of a session, waits for the steps that are still open
const SETTLE: Duration = Duration::from_secs(8);
/// How long a command that was stopped may take to be gone
const GONE: Duration = Duration::from_secs(3);
/// The most files of a step that the journal lists itself
const LISTED: usize = 1_000;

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
    began: SystemTime,
    /// Of a command: tells whether it is gone. Not needed when it ended by itself
    is_gone: Option<IsGone>,
}

/// From when to when a step went. The looks before and after it take longer, and the user may save a file meanwhile
pub struct Span {
    began: SystemTime,
    ended: SystemTime,
}

impl Span {
    /// Whether this file can have its last change from the step. For one that is gone nobody knows
    pub fn has(&self, path: &Path) -> bool {
        let meta = std::fs::symlink_metadata(path).ok();
        // A folder in its place isn't the file either
        let Some(meta) = meta.filter(|meta| !meta.is_dir()) else {
            return true;
        };
        // Not the time that a program can set
        let changed = Duration::new(meta.ctime().max(0) as u64, meta.ctime_nsec() as u32);
        let since = |time: SystemTime| time.duration_since(UNIX_EPOCH).unwrap_or_default();
        // Some disks and kernels count in larger pieces, and round down
        changed + COARSE >= since(self.began) && changed <= since(self.ended)
    }
}

const COARSE: Duration = Duration::from_millis(20);

pub type IsGone = Box<dyn Fn() -> bool + Send>;

impl Open {
    /// It ended by itself, or goes on as a background task
    pub fn end(mut self) {
        self.is_gone = None;
    }
}

impl Recorder {
    /// `dir`: `threads/<id>/undo`. `root`: the project. `capy`: capy's own folder
    pub fn new(dir: &Path, root: &Path, capy: &Path) -> (Self, Records) {
        let (jobs, queue) = std::sync::mpsc::channel::<Job>();
        let (news, records) = mpsc::unbounded_channel();
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let mut worker = Worker {
            contents: Contents::new(dir.join("files")),
            commands: Commands::new(dir, &root, capy),
            read: HashMap::new(),
            root,
            news: news.clone(),
        };
        let work = move || {
            for job in queue {
                job(&mut worker);
                // No process of git's stays while nobody asks
                if let Some(blobs) = &worker.contents.blobs {
                    blobs.rest();
                }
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

    fn tell(&self, work: impl FnOnce(&mut Worker) + Send + 'static) {
        let _ = self.jobs.send(Box::new(work));
    }

    /// A turn begins, so a command may come. The first look at the folder takes the longest
    pub fn get_ready(&self, turn: u64) {
        self.tell(move |worker| {
            let Worker {
                commands, contents, ..
            } = worker;
            commands.turn = turn;
            commands.get_ready(contents);
        });
    }

    pub fn task_started(&self, id: u64) {
        self.tell(move |worker| worker.commands.task_started(id));
    }

    pub fn task_ended(&self, id: u64) {
        self.tell(move |worker| {
            worker.look_between();
            worker.commands.task_ended(id);
        });
    }

    /// capy stopped while this command ran: find out what changed since
    pub fn finish_command(&self, step: FileStep) {
        let open = self.open.clone();
        open.send_modify(|open| *open += 1);
        self.tell(move |worker| {
            let files = worker.commands.interrupted(&step, &worker.contents);
            let step = worker.listed(FileStep {
                files: files.unwrap_or_default(),
                // It isn't done again the next time
                tree: None,
                ..step
            });
            let written = None;
            let _ = worker.news.send(News { step, written });
            open.send_modify(|open| *open -= 1);
        });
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
        if tokio::time::timeout(patience(SETTLE), all).await.is_err() {
            tracing::warn!("a step for /undo has no end yet");
        }
    }

    /// Everything that it was told before is done. Steps may still be open
    pub async fn catch_up(&self) {
        self.ask(|_| ()).await;
    }

    /// How much the steps changed, and whether the one at `check` changed files that were there before it. None: it takes
    /// longer than until then
    pub async fn count(
        &self,
        steps: Vec<Step>,
        check: Option<usize>,
        until: Instant,
    ) -> Option<(changes::Count, bool)> {
        let count = move |worker: &mut Worker| {
            let steps = worker.whole(steps);
            let changed_older = check.is_some_and(|at| changes::changed_older(&steps[at]));
            let count = changes::count(&steps, &worker.contents, until)?;
            Some((count, changed_older))
        };
        self.ask(count).await.flatten()
    }

    /// The steps with all their files, and the contents to read them
    pub async fn whole(&self, steps: Vec<Step>) -> Option<(Vec<Step>, Contents)> {
        self.ask(move |worker| {
            let steps = worker.whole(steps);
            let contents = worker.contents.again(worker.commands.blobs());
            (steps, contents)
        })
        .await
    }

    /// What would go back
    pub async fn plan(&self, steps: Vec<Step>) -> Option<(Plan, String)> {
        self.ask(move |worker| worker.plan(steps)).await
    }

    /// Record what background tasks have changed until now
    pub async fn look_between(&self) {
        self.ask(|worker| worker.look_between()).await;
    }

    /// Get ready to bring back what was agreed. What isn't any more as it was then stays. Nothing is touched yet, but
    /// everything that `/redo` needs is on the disk
    pub async fn prepare(&self, steps: Vec<Step>, agreed: Vec<Back>) -> Option<Plan> {
        self.ask(move |worker| worker.prepare(steps, &agreed)).await
    }

    /// Do it
    pub async fn carry_out(&self, steps: Vec<Step>, plan: Plan) -> Option<Done> {
        self.ask(move |worker| worker.carry_out(steps, plan)).await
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
                files: vec![Change {
                    path,
                    before,
                    mode,
                    ..Change::default()
                }],
                ..FileStep::default()
            })
        });
        let step = tokio::time::timeout(patience(BEGIN), begin)
            .await
            .ok()???;
        self.begin(step, None).await
    }

    /// A command is about to run. None: what it changes isn't recorded, and the journal has the reason
    pub async fn begin_command(&self, call_id: &str, ran: &str, is_gone: IsGone) -> Option<Open> {
        let begin = self.recorder.ask(|worker| {
            let Worker {
                commands,
                contents,
                news,
                ..
            } = worker;
            commands.begin(contents, news)
        });
        let tree = match tokio::time::timeout(patience(BEGIN), begin).await {
            Ok(Some(tree)) => tree,
            _ => Err(Problem::Slow.text().to_string()),
        };
        let step = FileStep {
            turn: self.turn,
            call_id: call_id.to_string(),
            ran: Some(ran.to_string()),
            ..FileStep::default()
        };
        match tree {
            Ok(tree) => {
                let tree = Some(tree);
                self.begin(FileStep { tree, ..step }, Some(is_gone)).await
            }
            Err(unknown) => {
                let step = FileStep {
                    done: true,
                    unknown: Some(unknown),
                    ..step
                };
                let written = None;
                let _ = self.recorder.news.send(News { step, written });
                None
            }
        }
    }

    async fn begin(&self, step: FileStep, is_gone: Option<IsGone>) -> Option<Open> {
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
            is_gone,
            began: SystemTime::now(),
        })
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let step = std::mem::take(&mut self.step);
        let is_gone = self.is_gone.take();
        let mut span = Span {
            began: self.began,
            ended: SystemTime::now(),
        };
        let open = self.recorder.open.clone();
        let news = self.recorder.news.clone();
        let job = move |worker: &mut Worker| {
            let step = match step.ran {
                Some(_) => {
                    if let Some(is_gone) = is_gone {
                        // It was stopped, but may still write in its last moment
                        let since = Instant::now();
                        while !is_gone() && since.elapsed() < patience(GONE) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        span.ended = SystemTime::now();
                    }
                    worker.end_command(step, &span)
                }
                None => worker.end_file(step, &span),
            };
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
    commands: Commands,
    /// By the tree before a command: what is another way now. From the last question
    read: HashMap<String, Vec<(FilePath, State)>>,
    root: PathBuf,
    news: mpsc::UnboundedSender<News>,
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

    fn end_file(&mut self, mut step: FileStep, span: &Span) -> FileStep {
        for change in &mut step.files {
            (change.after, _) = self.keep(&change.path);
            change.theirs = change.before != change.after && !span.has(&change.path);
        }
        step.done = true;
        step.files.retain(|change| change.before != change.after);
        self.commands.explain(&step.files);
        step
    }

    fn end_command(&mut self, step: FileStep, span: &Span) -> FileStep {
        let ended = self.commands.end(&self.contents, span);
        let mut step = step;
        match ended {
            Ok(difference) => {
                step.files = difference.files;
                step.ignored = difference.ignored;
                step.git = difference.git;
            }
            Err(unknown) => step.unknown = Some(unknown),
        }
        if step.files.is_empty() {
            step.tree = None;
        }
        step.done = true;
        self.listed(step)
    }

    /// The journal is read whole each time a thread is opened. A list that is too long for it goes elsewhere
    fn listed(&self, mut step: FileStep) -> FileStep {
        if step.files.len() > LISTED {
            let list = serde_json::to_vec(&step.files).map_err(std::io::Error::other);
            match list.and_then(|list| self.contents.keep(&list)) {
                Ok(id) => {
                    step.more = Some(id);
                    step.files.clear();
                }
                Err(e) => tracing::warn!("a long step for /undo goes into the journal: {e}"),
            }
        }
        step
    }

    /// The same steps, each with all of its files
    fn whole(&mut self, steps: Vec<Step>) -> Vec<Step> {
        if self.contents.blobs.is_none() {
            self.contents.blobs = self.commands.blobs();
        }
        let whole = steps.into_iter().map(|mut step| {
            if let Some(id) = &step.more {
                let list = self.contents.get(id).ok();
                let list = list.and_then(|list| serde_json::from_slice(&list).ok());
                step.files = list.unwrap_or_default();
            }
            step.read = match &step.tree {
                Some(tree) => self.read.get(tree).cloned(),
                None => Some(Vec::new()),
            };
            step
        });
        whole.collect()
    }

    /// Text of the user's can be in a file that a command made from one of theirs, and nowhere else since they deleted
    /// that. So find out what the commands could read then and nobody can now
    fn look_what_was_read(&mut self, steps: Vec<Step>) -> Vec<Step> {
        self.read.clear();
        let steps = self.whole(steps);
        let plan = rule::simple(&steps, &mut self.now());
        let backs = plan.back.iter().filter(|back| back.from.is_some());
        let backs: HashSet<&FilePath> = backs.map(|back| &back.path).collect();
        // Without one that goes there is no need to look
        let trees = steps.iter().filter_map(|step| {
            let is_in = step.files.iter().any(|file| backs.contains(&file.path));
            step.tree.clone().filter(|_| is_in)
        });
        let trees: BTreeSet<String> = trees.collect();
        if !trees.is_empty() {
            let Worker {
                commands,
                contents,
                news,
                ..
            } = self;
            match commands.changed_since(&trees, contents, news) {
                Ok(read) => self.read = read,
                Err(why) => tracing::warn!("what commands read isn't known for /undo: {why}"),
            }
        }
        let read = &self.read;
        let steps = steps.into_iter().map(|step| match &step.tree {
            Some(tree) => Step {
                read: read.get(tree).cloned(),
                ..step
            },
            None => step,
        });
        steps.collect()
    }

    fn look_between(&mut self) {
        let Worker {
            commands,
            contents,
            news,
            ..
        } = self;
        commands.look_between(contents, news);
    }

    fn now(&self) -> Now<'_> {
        Now {
            contents: &self.contents,
            states: HashMap::new(),
            pieces: HashMap::new(),
        }
    }

    /// The plan, and a name for it that is another one as soon as anything in it is
    fn plan(&mut self, steps: Vec<Step>) -> (Plan, String) {
        let steps = self.look_what_was_read(steps);
        let plan = rule::plan(&steps, &mut self.now());
        let name = Sha256::digest(format!("{plan:?}"));
        let name = name[..16].iter().map(|b| format!("{b:02x}")).collect();
        (plan, name)
    }

    fn prepare(&mut self, steps: Vec<Step>, agreed: &[Back]) -> Plan {
        let steps = &self.look_what_was_read(steps)[..];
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

    fn carry_out(&mut self, steps: Vec<Step>, plan: Plan) -> Done {
        let steps = self.whole(steps);
        let done = self.put_back(&steps, plan);
        self.commands.explain(&done.files);
        done
    }

    fn put_back(&self, steps: &[Step], plan: Plan) -> Done {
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
            ..Change::default()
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

    fn finish(&mut self, planned: Vec<Change>) -> Vec<Change> {
        self.whole(Vec::new());
        let states = planned
            .iter()
            .flat_map(|change| [&change.before, &change.after]);
        let ids: HashSet<&str> = states.flatten().filter_map(State::id).collect();
        for change in &planned {
            let known = |state: &State| {
                let id = state.id().filter(|id| ids.contains(id));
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
