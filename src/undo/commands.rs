//! What commands change: a look at the whole folder before each one and after it. It has limits, and beyond them the
//! command just runs, without a record. The first look is made on a thread of its own, so that file tools don't wait
//! for it.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;

use super::contents::Contents;
use super::git::{Blobs, Own, Problem, Project, Until, in_project, output};
use super::recorder::{News, Span, patience};
use super::store::{Difference, Snapshot, Store};
use super::{Change, FilePath, FileStep, State};

/// The longest that the first look may take, and each other one
const FIRST: Duration = Duration::from_secs(20);
const EACH: Duration = Duration::from_secs(4);
/// A command waits this long for the first look, and then runs without a record
const WAIT: Duration = Duration::from_secs(4);
/// So many that take over two seconds, and it isn't worth it
const SLOW: Duration = Duration::from_secs(2);
const MANY_SLOW: usize = 3;
/// Larger than this, and the store is begun again
const MAX_STORE: u64 = 1024 * 1024 * 1024;
/// What the project's git still has is copied, up to this many contents for each step
const MAX_COPIED: usize = 1_000;

type First = Result<(Store, Snapshot), String>;

enum Folder {
    /// Nothing has asked for it yet
    Unknown,
    Beginning(Receiver<First>),
    Ready(Box<Store>),
    /// Why, for the user
    Off(String),
}

pub struct Commands {
    dir: PathBuf,
    root: PathBuf,
    /// capy's own folder
    capy: PathBuf,
    folder: Folder,
    last: Option<Snapshot>,
    slow: usize,
    failed: usize,
    /// A command runs
    is_open: bool,
    /// Background tasks that run, and those that ran since the last look
    tasks: BTreeSet<u64>,
    ran: BTreeSet<u64>,
    /// What capy itself did since the last look: before and after
    explained: HashMap<FilePath, (Option<State>, Option<State>)>,
    /// Stops the first look, which has a thread of its own
    given_up: Arc<AtomicBool>,
    /// The one that runs, or ran last
    pub turn: u64,
}

impl Drop for Commands {
    fn drop(&mut self) {
        self.given_up.store(true, Ordering::Relaxed);
    }
}

impl Commands {
    pub fn new(dir: &Path, root: &Path, capy: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            root: root.to_path_buf(),
            capy: capy.to_path_buf(),
            folder: Folder::Unknown,
            last: None,
            slow: 0,
            failed: 0,
            is_open: false,
            tasks: BTreeSet::new(),
            ran: BTreeSet::new(),
            explained: HashMap::new(),
            turn: 0,
            given_up: Arc::default(),
        }
    }

    fn git_dir(&self) -> PathBuf {
        self.dir.join("git")
    }

    /// The first look begins, unless it was made
    pub fn get_ready(&mut self, contents: &mut Contents) {
        if let Folder::Ready(store) = &self.folder
            && store.size > MAX_STORE
        {
            tracing::info!("the record for /undo is over 1 GB and is begun again");
            contents.blobs = None;
            self.last = None;
            self.folder = Folder::Unknown;
            let _ = fs::remove_dir_all(self.git_dir());
            let _ = fs::remove_dir_all(self.dir.join("files"));
        }
        if !matches!(self.folder, Folder::Unknown) {
            return;
        }
        let (tell, first) = channel();
        let (dir, root, capy) = (self.git_dir(), self.root.clone(), self.capy.clone());
        let until = Until::unless(patience(FIRST), &self.given_up);
        let look = move || {
            let since = Instant::now();
            let looked = first_look(&dir, &root, &capy, &until);
            tracing::debug!("the first look for /undo took {:?}", since.elapsed());
            let _ = tell.send(looked);
        };
        let started = std::thread::Builder::new()
            .name("undo-first".into())
            .spawn(look);
        self.folder = match started {
            Ok(_) => Folder::Beginning(first),
            Err(e) => Folder::Off(Problem::Failed(e.to_string()).text().into()),
        };
    }

    /// The store, once it is there
    fn store(&mut self, wait: Duration) -> Result<&mut Store, String> {
        if let Folder::Beginning(first) = &self.folder {
            match first.recv_timeout(wait) {
                Ok(Ok((store, snapshot))) => {
                    self.last = Some(snapshot);
                    self.explained.clear();
                    self.folder = Folder::Ready(Box::new(store));
                }
                Ok(Err(why)) => self.folder = Folder::Off(why),
                Err(RecvTimeoutError::Timeout) => return Err(Problem::Slow.text().into()),
                Err(RecvTimeoutError::Disconnected) => {
                    self.folder = Folder::Off(Problem::Failed(String::new()).text().into());
                }
            }
        }
        match &mut self.folder {
            Folder::Ready(store) => Ok(store),
            Folder::Off(why) => Err(why.clone()),
            _ => Err(Problem::Failed(String::new()).text().into()),
        }
    }

    /// A look at the folder, and what is different since the last one
    fn look(&mut self, contents: &Contents) -> Result<Option<Difference>, String> {
        let last = self.last.take();
        let since = Instant::now();
        let until = &Until::within(patience(EACH));
        let store = self.store(patience(WAIT))?;
        let looked = store.snapshot(until).and_then(|now| {
            let difference = match &last {
                Some(last) => Some(store.difference(last, &now, contents, until)?),
                None => None,
            };
            Ok((now, difference))
        });
        let took = since.elapsed();
        tracing::debug!("a look for /undo took {took:?}");
        match looked {
            Ok((now, difference)) => {
                self.last = Some(now);
                self.slow += usize::from(took > patience(SLOW));
                if self.slow >= MANY_SLOW {
                    self.off(&Problem::Slow);
                }
                Ok(difference)
            }
            Err(problem) => {
                tracing::warn!("a command isn't recorded for /undo: {problem:?}");
                match &problem {
                    Problem::Slow => self.slow += 1,
                    Problem::Failed(_) => {
                        // Perhaps it was only the index
                        self.failed += 1;
                        Store::forget_index(&self.git_dir());
                        if self.failed < MANY_SLOW {
                            self.folder = Folder::Unknown;
                        }
                    }
                    Problem::TooLarge | Problem::NotInstalled => self.off(&problem),
                }
                if self.slow.max(self.failed) >= MANY_SLOW {
                    self.off(&problem);
                }
                Err(problem.text().into())
            }
        }
    }

    fn off(&mut self, problem: &Problem) {
        self.last = None;
        self.folder = Folder::Off(problem.text().into());
    }

    /// Right before a command. Gives back the name of the tree
    pub fn begin(
        &mut self,
        contents: &mut Contents,
        news: &UnboundedSender<News>,
    ) -> Result<String, String> {
        if matches!(self.folder, Folder::Unknown) {
            self.get_ready(contents);
        }
        self.store(patience(WAIT))?;
        if self.last.is_none() {
            // After one that went wrong
            self.look(contents)?;
        } else {
            self.between(contents, news)?;
        }
        if contents.blobs.is_none() {
            contents.blobs = self.blobs();
        }
        let last = self.last.as_ref();
        let last = last.ok_or_else(|| Problem::Slow.text().to_string())?;
        self.is_open = true;
        Ok(last.tree().to_string())
    }

    /// And after it
    pub fn end(&mut self, contents: &Contents, ran: &Span) -> Result<Difference, String> {
        self.is_open = false;
        self.ran = self.tasks.clone();
        self.explained.clear();
        let mut difference = self.look(contents)?.unwrap_or_default();
        for change in &mut difference.files {
            change.theirs = !change.by_git && !ran.has(&change.path);
        }
        // The project may lose what isn't in a commit any more
        let before = difference.files.iter().filter(|change| !change.by_git);
        let ids = before.filter_map(|change| change.before.as_ref()?.id());
        for id in ids.take(MAX_COPIED) {
            let loose = self.git_dir().join("objects").join(&id[..2]).join(&id[2..]);
            if !loose.exists()
                && !contents.has(id)
                && let Ok(content) = contents.get(id)
                && let Err(e) = contents.keep(&content)
            {
                tracing::warn!("couldn't keep a file for /undo: {e}");
                break;
            }
        }
        Ok(difference)
    }

    /// What changed since the last look isn't capy's. While a background task runs, the journal has it
    fn between(&mut self, contents: &Contents, news: &UnboundedSender<News>) -> Result<(), String> {
        let tasks: Vec<u64> = std::mem::replace(&mut self.ran, self.tasks.clone())
            .into_iter()
            .collect();
        let explained = std::mem::take(&mut self.explained);
        let difference = self.look(contents)?.unwrap_or_default();
        if tasks.is_empty() {
            return Ok(());
        }
        let files = difference.files.into_iter().filter_map(|change| {
            match explained.get(&change.path) {
                // capy's tool, and then perhaps the task
                Some((before, after)) if *before == change.before => {
                    (*after != change.after).then(|| Change {
                        before: after.clone(),
                        ..change
                    })
                }
                _ => Some(change),
            }
        });
        let files: Vec<Change> = files.collect();
        if !files.is_empty() {
            let step = FileStep {
                turn: self.turn,
                done: true,
                files,
                tasks,
                ..FileStep::default()
            };
            let _ = news.send(News {
                step,
                written: None,
            });
        }
        Ok(())
    }

    /// The files of these trees that are something else now, as they were in them. Somebody waits for this, but knows it
    pub fn changed_since(
        &mut self,
        trees: &BTreeSet<String>,
        contents: &mut Contents,
        news: &UnboundedSender<News>,
    ) -> Result<HashMap<String, Vec<(FilePath, State)>>, String> {
        if self.is_open {
            // Its end needs the look from before it
            return Err("a command has no end yet".into());
        }
        if matches!(self.folder, Folder::Unknown) {
            self.get_ready(contents);
        }
        let mut other = None;
        let (store, now) = match self.store(patience(FIRST)).err() {
            None => {
                match self.last {
                    Some(_) => self.between(contents, news)?,
                    None => drop(self.look(contents)?),
                }
                let now = self.last.clone();
                (self.store(Duration::ZERO)?, now)
            }
            // Switched off since then, as it was too slow before each command
            Some(_) => {
                let until = Until::within(patience(FIRST));
                let (store, now) = first_look(&self.git_dir(), &self.root, &self.capy, &until)?;
                (other.insert(store), Some(now))
            }
        };
        let now = now.ok_or_else(|| Problem::Slow.text().to_string())?;
        let until = Until::within(patience(FIRST));
        let changed = store.changed_since(trees, &now, &until);
        changed.map_err(|problem| problem.text().into())
    }

    pub fn look_between(&mut self, contents: &Contents, news: &UnboundedSender<News>) {
        let can = matches!(self.folder, Folder::Ready(_)) && self.last.is_some();
        if can && !self.is_open && !self.ran.is_empty() {
            let _ = self.between(contents, news);
        }
    }

    pub fn task_started(&mut self, id: u64) {
        self.tasks.insert(id);
        self.ran.insert(id);
    }

    pub fn task_ended(&mut self, id: u64) {
        self.tasks.remove(&id);
        if !self.is_open {
            self.ran.remove(&id);
        }
    }

    /// A file tool, or an undo
    pub fn explain(&mut self, files: &[Change]) {
        for change in files {
            let after = change.after.clone();
            match self.explained.get_mut(&change.path) {
                Some(known) => known.1 = after,
                None => {
                    let states = (change.before.clone(), after);
                    self.explained.insert(change.path.clone(), states);
                }
            }
        }
    }

    /// What changed since this command began, which capy didn't see the end of
    pub fn interrupted(&mut self, step: &FileStep, contents: &Contents) -> Option<Vec<Change>> {
        let tree = step.tree.as_ref()?;
        // The beginning of a session: nobody waits for this
        if matches!(self.folder, Folder::Unknown) {
            let looked = first_look(
                &self.git_dir(),
                &self.root,
                &self.capy,
                &Until::within(patience(FIRST)),
            );
            self.folder = match looked {
                Ok((store, snapshot)) => {
                    self.last = Some(snapshot);
                    Folder::Ready(Box::new(store))
                }
                Err(why) => Folder::Off(why),
            };
        }
        if self.last.is_none() {
            self.look(contents).ok()?;
        }
        let now = self.last.clone()?;
        let store = self.store(Duration::ZERO).ok()?;
        store
            .changes_since(tree, &now, &Until::within(patience(EACH)))
            .ok()
    }

    /// For reading contents, also when nothing is recorded in this session
    pub fn blobs(&self) -> Option<Blobs> {
        let dir = self.git_dir();
        if !dir.join("HEAD").exists() {
            return None;
        }
        let project = Project::find(&self.root, &Until::within(patience(EACH)));
        Some(Blobs::new(Own {
            dir,
            top: self.root.clone(),
            project: project.ok().flatten(),
        }))
    }
}

/// Everything until the first snapshot. The error is for the user
fn first_look(dir: &Path, root: &Path, capy: &Path, until: &Until) -> First {
    let told = |problem: Problem| {
        tracing::info!("commands aren't recorded for /undo: {problem:?}");
        problem.text().to_string()
    };
    // Hundreds of tests have a session in the checkout, and none of them is about this
    if cfg!(test) && root == Path::new(env!("CARGO_MANIFEST_DIR")) {
        return Err("a test".into());
    }
    let project = Project::find(root, until).map_err(told)?;
    let homes: Vec<PathBuf> = std::env::home_dir()
        .and_then(|home| home.canonicalize().ok())
        .into_iter()
        .collect();
    let holds_home = |top: &Path| homes.iter().any(|home| home.starts_with(top));
    // Some keep their settings in a repository that is all of the home folder
    let project = project.filter(|project| !holds_home(&project.top));
    let top = project
        .as_ref()
        .map_or_else(|| root.to_path_buf(), |project| project.top.clone());
    let top = top.canonicalize().unwrap_or(top);
    if holds_home(&top) {
        return Err("this is your home folder".into());
    }
    let capy = capy.canonicalize().unwrap_or_else(|_| capy.to_path_buf());
    if capy.starts_with(&top) {
        // Unless git ignores it
        let mut ask = in_project(&top);
        ask.args(["check-ignore", "-q"]).arg(&capy);
        if project.is_none() || output(ask, None, until).is_err() {
            return Err("capy's own folder is in this one".into());
        }
    }
    let own = Own {
        dir: dir.to_path_buf(),
        top,
        project,
    };
    let looked = Store::open(own.clone(), until).and_then(|mut store| {
        let snapshot = store.snapshot(until)?;
        Ok((store, snapshot))
    });
    match looked {
        // Whatever is wrong with what was there, a new one is better
        Err(Problem::Failed(why)) => {
            tracing::warn!("the record for /undo is begun again: {why}");
            Store::forget_index(dir);
            let mut store = Store::open(own, until).map_err(told)?;
            let snapshot = store.snapshot(until).map_err(told)?;
            Ok((store, snapshot))
        }
        looked => looked.map_err(told),
    }
}
