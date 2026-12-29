//! All threads under `~/.capy`: the per-thread lock, creating and opening journals (with repair), `meta.json`,
//! image blobs, listing for `/resume` and `capy threads`, removal and retention.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::journal::{
    self, INTERRUPTED_TEXT, Journal, Record, RecordBody, Synthetic, ThreadStarted, Totals,
    TurnOutcome,
};
use super::{Error, ThreadId, now_ms};
use crate::compact::TurnKind;
use crate::llm::{Message, ToolResult};
use crate::paths::{self, Home};

/// Default for `[threads] keep_days`
/// How long files can be brought back after a thread was last used
const KEEP_UNDO: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub const DEFAULT_KEEP_DAYS: u32 = 90;

/// How long `lock` keeps trying before it reports the thread as taken. A listing probes locks for a moment
/// (`is_live`), and that must not make a starting daemon give up.
const LOCK_ATTEMPTS: u32 = 5;
const LOCK_RETRY: Duration = Duration::from_millis(10);

/// The exclusive lock on `run/<id>.lock`: the proof that this process is the thread's only writer.
/// Released, and the file removed, on drop.
#[derive(Debug)]
pub struct ThreadLock {
    id: ThreadId,
    path: PathBuf,
    #[cfg_attr(not(unix), allow(dead_code))]
    file: File,
}

impl ThreadLock {
    pub fn id(&self) -> ThreadId {
        self.id
    }
}

/// For a daemon that hands its lock to the next version of itself. The lock belongs to the open file, so whoever has
/// the descriptor has the lock
#[cfg(unix)]
impl std::os::fd::AsFd for ThreadLock {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl Drop for ThreadLock {
    fn drop(&mut self) {
        // Removed while still held. Every taker checks after locking that the path still names the file it
        // locked, so a process that opened the old file just before this cannot think it owns the thread.
        let _ = fs::remove_file(&self.path);
    }
}

/// Does the open `file` still sit at `path`?
#[cfg(unix)]
fn same_file(file: &File, path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let held = file.metadata()?;
    match fs::metadata(path) {
        Ok(now) => Ok(held.dev() == now.dev() && held.ino() == now.ino()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(not(unix))]
fn same_file(_: &File, _: &Path) -> io::Result<bool> {
    Ok(true)
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// By name
type Contents = HashMap<String, Vec<u8>>;

/// Image bytes by sha256 in `threads/<id>/blobs/`, kept out of the journal
#[derive(Debug, Clone)]
pub struct BlobStore {
    /// None when the thread is not persisted
    dir: Option<PathBuf>,
    /// Where new ones go then
    memory: Option<Arc<Mutex<Contents>>>,
}

impl BlobStore {
    pub(crate) fn new(dir: Option<PathBuf>) -> Self {
        let memory = dir.is_none().then(Arc::default);
        Self { dir, memory }
    }

    /// The same blobs, with new ones only in memory
    pub(crate) fn in_memory(&self) -> Self {
        let mut store = self.clone();
        store.memory.get_or_insert_default();
        store
    }

    /// Store `bytes` (once per content) and return the name to put in the journal
    pub fn put(&self, bytes: &[u8]) -> io::Result<String> {
        let hash: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if let Some(memory) = &self.memory {
            let mut memory = memory.lock().unwrap_or_else(PoisonError::into_inner);
            memory.entry(hash.clone()).or_insert_with(|| bytes.to_vec());
        } else if let Some(dir) = &self.dir {
            let path = dir.join(&hash);
            if !path.exists() {
                paths::create_private_dir_all(dir)?;
                paths::write_private_atomic(&path, bytes)?;
            }
        }
        Ok(hash)
    }

    /// The bytes of a blob. None when missing, unreadable, or when `name` is not a sha256 (a damaged or crafted
    /// journal must not name other files).
    pub fn get(&self, name: &str) -> Option<Vec<u8>> {
        let valid = name.len() == 64
            && name
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !valid {
            return None;
        }
        if let Some(memory) = &self.memory {
            let memory = memory.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(bytes) = memory.get(name) {
                return Some(bytes.clone());
            }
        }
        fs::read(self.dir.as_ref()?.join(name)).ok()
    }
}

/// `meta.json`: what a listing shows without reading the journal. A cache: always rebuildable from the journal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadMeta {
    pub format: u32,
    pub id: ThreadId,
    #[serde(default)]
    pub title: String,
    pub workspace_root: PathBuf,
    pub project_dir: PathBuf,
    #[serde(default)]
    pub capy_version: String,
    #[serde(default)]
    pub created_ms: u64,
    #[serde(default)]
    pub updated_ms: u64,
    /// `provider/id`
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// Number of turns started
    #[serde(default)]
    pub turns: u64,
    /// How the latest finished turn ended; `interrupted` is shown as a flag in listings
    #[serde(default)]
    pub last_outcome: Option<TurnOutcome>,
    #[serde(default)]
    pub last_seq: u64,
    /// The message that gave the title was taken back, and the next one gives another
    #[serde(skip)]
    retitle: bool,
}

/// Not one that only tells the model, or an older capy, what the user did
fn is_said(message: &journal::UserMessage) -> bool {
    !message.note && message.commands.is_empty()
}

impl ThreadMeta {
    pub(crate) fn new(started: &ThreadStarted) -> Self {
        Self {
            format: journal::FORMAT,
            id: started.id,
            title: String::new(),
            workspace_root: started.workspace_root.clone(),
            project_dir: started.project_dir.clone(),
            capy_version: started.capy_version.clone(),
            created_ms: 0,
            updated_ms: 0,
            model: None,
            effort: None,
            turns: 0,
            last_outcome: None,
            last_seq: 0,
            retitle: false,
        }
    }

    /// Fold one more record in
    pub(crate) fn apply(&mut self, record: &Record) {
        self.updated_ms = self.updated_ms.max(record.ts);
        self.last_seq = record.seq;
        match &record.body {
            RecordBody::ThreadStarted(started) => {
                self.created_ms = record.ts;
                self.capy_version = started.capy_version.clone();
            }
            RecordBody::TurnStarted {
                model,
                effort,
                kind,
                ..
            } => {
                // `/compact` isn't a turn to the user
                self.turns += u64::from(*kind != Some(TurnKind::Compact));
                self.model = Some(model.clone());
                self.effort = effort.clone();
            }
            RecordBody::ModelChanged { model, effort } => {
                self.model = Some(model.clone());
                self.effort = effort.clone();
            }
            RecordBody::UserMessage(message)
                if is_said(message) && (self.title.is_empty() || self.retitle) =>
            {
                self.title = journal::title_from(&message.shown);
                self.retitle = false;
            }
            // Until there is a message
            RecordBody::UserCommand(command) if self.title.is_empty() => {
                self.title = journal::title_from(&format!("! {}", command.command));
                self.retitle = true;
            }
            RecordBody::TurnEnded { outcome, .. } => self.last_outcome = Some(*outcome),
            _ => {}
        }
    }

    fn from_records(started: &ThreadStarted, records: &[Record]) -> Self {
        let mut meta = Self::new(started);
        meta.recount(records);
        meta
    }

    /// Begin again with these records. Turns that were taken back don't count
    pub(crate) fn recount(&mut self, records: &[Record]) {
        self.title.clear();
        self.retitle = false;
        self.turns = 0;
        self.last_outcome = None;
        for (record, counts) in records.iter().zip(journal::counting(records)) {
            let known = (!counts).then(|| self.clone());
            self.apply(record);
            if let Some(known) = known {
                self.title = known.title;
                self.retitle = known.retitle;
                self.turns = known.turns;
                self.last_outcome = known.last_outcome;
            }
        }
        if self.title.is_empty() {
            // The old one stays until there is another message
            let first = records.iter().find_map(|record| match &record.body {
                RecordBody::UserMessage(message) if is_said(message) => Some(&message.shown),
                _ => None,
            });
            self.title = first.map(|s| journal::title_from(s)).unwrap_or_default();
            self.retitle = true;
        }
    }

    pub(crate) fn write(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        paths::write_private_atomic(path, &bytes)
    }

    fn read(path: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    }
}

/// One row of a listing
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadSummary {
    pub meta: ThreadMeta,
    /// A process holds the thread's lock
    pub live: bool,
}

/// What opening a thread found and fixed
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Repair {
    /// Bytes cut off the end of the journal (a torn last line, or garbage)
    pub truncated_bytes: u64,
    /// Where the cut-off bytes were saved when they held complete lines, so nothing readable is thrown away
    pub saved_to: Option<PathBuf>,
    /// The turn that had no `turn_ended` and was closed as interrupted
    pub interrupted_turn: Option<u64>,
    /// Its tool calls that got an "interrupted" result
    pub interrupted_calls: Vec<String>,
}

impl Repair {
    #[allow(dead_code, reason = "the tests use it")]
    pub fn is_empty(&self) -> bool {
        *self == Repair::default()
    }
}

/// A thread opened by its owner: the writer positioned at the end, and everything the session needs
#[derive(Debug)]
pub struct Opened {
    pub journal: Journal,
    pub started: ThreadStarted,
    /// Every record in order, repair records included: the replay source for clients
    pub records: Vec<Record>,
    /// The conversation as the model gets it, valid for the next request
    pub history: Vec<Arc<Message>>,
    pub totals: Totals,
    pub repair: Repair,
}

/// What `prune` did
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PruneReport {
    pub removed: Vec<ThreadId>,
    /// Old enough, but a live process holds them
    pub skipped_live: Vec<ThreadId>,
}

/// The threads under one capy home
#[derive(Debug, Clone)]
pub struct ThreadStore {
    home: Home,
    persist: bool,
}

impl ThreadStore {
    pub fn new(home: Home) -> Self {
        Self {
            home,
            persist: true,
        }
    }

    /// The store under `CAPY_HOME` or `~/.capy`; None without either
    pub fn from_env(persist: bool) -> Option<Self> {
        Home::from_env().map(|home| Self::new(home).with_persist(persist))
    }

    /// `[threads] persist = false`: new threads are not written to disk at all (no journal, no meta, no blobs),
    /// so they cannot be resumed or recovered. Locks still work. Threads already on disk open as usual.
    pub fn with_persist(mut self, persist: bool) -> Self {
        self.persist = persist;
        self
    }

    /// Where a sub-agent's journal goes: directly into `dir`
    pub fn nested(&self, dir: PathBuf) -> Self {
        Self {
            home: self.home.nested(dir),
            persist: self.persist,
        }
    }

    pub fn home(&self) -> &Home {
        &self.home
    }

    pub fn persists(&self) -> bool {
        self.persist
    }

    /// Take the thread's exclusive lock (`run/<id>.lock`, `File::try_lock`). Fails with `Locked` when another
    /// process, or another handle in this one, holds it.
    pub fn lock(&self, id: ThreadId) -> Result<ThreadLock, Error> {
        let run = self.home.run_dir();
        self.home.ensure_private_dir(&run)?;
        let path = self.home.lock_file(id);
        let mut busy = 0;
        loop {
            let file = open_lock_file(&path)?;
            match file.try_lock() {
                Ok(()) => {
                    if same_file(&file, &path)? {
                        return Ok(ThreadLock { id, path, file });
                    }
                    // The previous owner removed the file between our open and our lock: start over
                }
                Err(TryLockError::WouldBlock) => {
                    busy += 1;
                    if busy >= LOCK_ATTEMPTS {
                        return Err(Error::Locked(id));
                    }
                    std::thread::sleep(LOCK_RETRY);
                }
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }

    /// The lock on `file`, which this process already had before it became another version of capy. Fails when it isn't
    /// this thread's lock file, or someone else has it
    pub fn adopt_lock(&self, id: ThreadId, file: File) -> Result<ThreadLock, Error> {
        let path = self.home.lock_file(id);
        if !same_file(&file, &path)? {
            return Err(Error::Misuse(format!(
                "the inherited lock is not {}",
                path.display()
            )));
        }
        match file.try_lock() {
            Ok(()) => Ok(ThreadLock { id, path, file }),
            Err(TryLockError::WouldBlock) => Err(Error::Locked(id)),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// Does a live process hold the thread's lock? Never creates anything.
    pub fn is_live(&self, id: ThreadId) -> bool {
        let Ok(file) = File::open(self.home.lock_file(id)) else {
            return false;
        };
        matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock))
    }

    /// Is there a journal for this thread?
    pub fn exists(&self, id: ThreadId) -> bool {
        self.home.journal_file(id).is_file()
    }

    /// Start the journal of a new thread: create `threads/<id>/` and write `thread_started` as record 0.
    /// Call it at the first user message, so a thread nobody typed into leaves nothing behind.
    pub fn create(&self, lock: &ThreadLock, started: ThreadStarted) -> Result<Journal, Error> {
        let id = started.id;
        if lock.id != id {
            return Err(Error::Misuse(format!(
                "the lock is for thread {}, not {}",
                lock.id.short(),
                id.short()
            )));
        }
        let path = self.home.journal_file(id);
        let meta = ThreadMeta::new(&started);
        let mut journal = if self.persist {
            self.home.ensure_private_dir(&self.home.threads_dir())?;
            let dir = self.home.thread_dir(id);
            paths::create_private_dir_all(&dir)?;
            let file = match paths::create_new_append_private(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(Error::Misuse(format!(
                        "thread {} already has a journal",
                        id.short()
                    )));
                }
                Err(e) => return Err(e.into()),
            };
            Journal::new(
                id,
                Some(file),
                path,
                0,
                BlobStore::new(Some(self.home.blobs_dir(id))),
                meta,
                Some(self.home.meta_file(id)),
            )?
        } else {
            Journal::new(id, None, path, 0, BlobStore::new(None), meta, None)?
        };
        journal.append(RecordBody::ThreadStarted(Box::new(started)))?;
        Ok(journal)
    }

    /// Open a thread as its owner and repair it (design 3.5):
    /// 1. cut the file at the first line that is not a complete JSON line (a torn write),
    /// 2. give every tool call of an unfinished last turn an "interrupted" result and end that turn as
    ///    `interrupted`,
    /// 3. rebuild the history, which is then valid for the next request. Nothing is re-sent.
    pub fn open(&self, lock: &ThreadLock) -> Result<Opened, Error> {
        let id = lock.id;
        let path = self.home.journal_file(id);
        if !path.is_file() {
            return Err(Error::NotFound(id.short()));
        }
        let read = journal::read_records(&path)?;
        let mut repair = Repair::default();
        if read.bad_tail {
            let (cut, saved) = cut_tail(&path, read.good_len)?;
            repair.truncated_bytes = cut;
            repair.saved_to = saved;
        }
        let mut records = read.records;
        let started = journal::check_start(&path, &records)?;
        let next_seq = records.last().map_or(0, |r| r.seq + 1);
        let file = paths::open_append_private(&path)?;
        let meta = ThreadMeta::from_records(&started, &records);
        let mut journal = Journal::new(
            id,
            Some(file),
            path,
            next_seq,
            BlobStore::new(Some(self.home.blobs_dir(id))),
            meta,
            Some(self.home.meta_file(id)),
        )?;

        if let Some((turn, calls)) = journal::open_turn(&records) {
            for call_id in &calls {
                let result = ToolResult {
                    call_id: call_id.clone(),
                    content: INTERRUPTED_TEXT.to_string(),
                    is_error: true,
                    images: Vec::new(),
                };
                records.push(journal.tool_result(turn, &result, Some(Synthetic::Interrupted))?);
            }
            records.push(journal.append(RecordBody::TurnEnded {
                reason: None,
                turn,
                outcome: TurnOutcome::Interrupted,
                error: None,
                changes: None,
            })?);
            repair.interrupted_turn = Some(turn);
            repair.interrupted_calls = calls;
        } else {
            // meta.json may be missing or behind (a crash between the journal write and the rename)
            let _ = journal.write_meta();
            if repair.truncated_bytes > 0 {
                journal.sync()?;
            }
        }

        let history = journal::rebuild_history(&records, journal.blobs());
        let totals = journal::totals(&records);
        Ok(Opened {
            journal,
            started,
            records,
            history,
            totals,
            repair,
        })
    }

    /// One thread's summary, without opening it
    pub fn meta(&self, id: ThreadId) -> Option<ThreadMeta> {
        ThreadMeta::read(&self.home.meta_file(id))
            .filter(|meta| meta.id == id)
            .or_else(|| self.meta_from_journal(id))
    }

    /// Every thread, most recently active first. Reads `meta.json` only (the journal when that is missing or
    /// damaged); contacts no process. Threads whose files can't be read are left out.
    pub fn list(&self) -> Result<Vec<ThreadSummary>, Error> {
        let mut rows = Vec::new();
        for id in self.ids()? {
            if let Some(meta) = self.meta(id) {
                rows.push(ThreadSummary {
                    live: self.is_live(id),
                    meta,
                });
            }
        }
        rows.sort_by(|a, b| {
            b.meta
                .updated_ms
                .cmp(&a.meta.updated_ms)
                .then(b.meta.id.cmp(&a.meta.id))
        });
        Ok(rows)
    }

    /// The threads of one project (`project_dir`: the Git top level or the workspace root)
    pub fn list_project(&self, project_dir: &Path) -> Result<Vec<ThreadSummary>, Error> {
        let mut rows = self.list()?;
        rows.retain(|row| row.meta.project_dir == project_dir);
        Ok(rows)
    }

    /// The thread a full id or a unique prefix (any case, hyphens optional) names
    pub fn resolve(&self, prefix: &str) -> Result<ThreadId, Error> {
        let prefix = prefix.trim();
        let found: Vec<ThreadId> = self
            .ids()?
            .into_iter()
            .filter(|id| id.matches_prefix(prefix))
            .collect();
        match found.as_slice() {
            [] => Err(Error::NotFound(prefix.to_string())),
            [id] => Ok(*id),
            _ => Err(Error::Ambiguous(prefix.to_string(), found)),
        }
    }

    /// `capy threads rm`: delete a thread that no process holds
    pub fn remove(&self, id: ThreadId) -> Result<(), Error> {
        let dir = self.home.thread_dir(id);
        if !dir.exists() {
            return Err(Error::NotFound(id.short()));
        }
        let _lock = self.lock(id)?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    /// Retention: delete threads with no activity for `keep_days` days, skipping live ones (held locks, the
    /// caller's own included). `keep_days = 0` keeps everything.
    pub fn prune(&self, keep_days: u32, now: SystemTime) -> Result<PruneReport, Error> {
        let mut report = PruneReport::default();
        self.prune_undo(now)?;
        if keep_days == 0 {
            return Ok(report);
        }
        let keep = Duration::from_secs(u64::from(keep_days) * 24 * 60 * 60);
        let cutoff_ms = now
            .checked_sub(keep)
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);
        for id in self.ids()? {
            if self.last_activity_ms(id) >= cutoff_ms {
                continue;
            }
            match self.lock(id) {
                Ok(_lock) => {
                    fs::remove_dir_all(self.home.thread_dir(id))?;
                    report.removed.push(id);
                }
                Err(Error::Locked(_)) => report.skipped_live.push(id),
                Err(e) => return Err(e),
            }
        }
        Ok(report)
    }

    /// What `/undo` needs is large, so it goes earlier than the thread
    fn prune_undo(&self, now: SystemTime) -> Result<(), Error> {
        let cutoff = now.duration_since(UNIX_EPOCH).unwrap_or_default();
        let cutoff = cutoff.saturating_sub(KEEP_UNDO).as_millis() as u64;
        for id in self.ids()? {
            let dir = self.home.undo_dir(id);
            if !dir.exists() || self.last_activity_ms(id) >= cutoff {
                continue;
            }
            match self.lock(id) {
                Ok(_lock) => fs::remove_dir_all(dir)?,
                Err(Error::Locked(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Thread directories with a valid id as their name, oldest first. Anything else in `threads/` is left alone.
    fn ids(&self) -> Result<Vec<ThreadId>, Error> {
        let entries = match fs::read_dir(self.home.threads_dir()) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut ids: Vec<ThreadId> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .collect();
        ids.sort();
        Ok(ids)
    }

    fn meta_from_journal(&self, id: ThreadId) -> Option<ThreadMeta> {
        let path = self.home.journal_file(id);
        let read = journal::read_records(&path).ok()?;
        let started = journal::check_start(&path, &read.records).ok()?;
        Some(ThreadMeta::from_records(&started, &read.records))
    }

    /// Unix ms of the thread's last record, from `meta.json`, else the files' modification times
    fn last_activity_ms(&self, id: ThreadId) -> u64 {
        if let Some(meta) = ThreadMeta::read(&self.home.meta_file(id))
            && meta.updated_ms > 0
        {
            return meta.updated_ms;
        }
        [self.home.journal_file(id), self.home.thread_dir(id)]
            .iter()
            .filter_map(|path| fs::metadata(path).ok()?.modified().ok())
            .filter_map(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .max()
            .unwrap_or(0)
    }
}

/// Cut the journal back to `good_len`. Returns the bytes cut and, when they held at least one complete line
/// (more than a torn last write), where they were saved.
fn cut_tail(path: &Path, good_len: u64) -> Result<(u64, Option<PathBuf>), Error> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    if len <= good_len {
        return Ok((0, None));
    }
    let mut tail = Vec::new();
    file.seek(SeekFrom::Start(good_len))?;
    file.read_to_end(&mut tail)?;
    let mut saved = None;
    if tail.contains(&b'\n') {
        let name = format!("journal.jsonl.discarded-{}", now_ms());
        let target = path.with_file_name(name);
        paths::write_private_atomic(&target, &tail)?;
        saved = Some(target);
    }
    file.set_len(good_len)?;
    file.sync_data()?;
    Ok((len - good_len, saved))
}
