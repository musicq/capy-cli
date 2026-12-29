//! What a whole folder looks like, again and again, for the steps of commands: a git folder of capy's own, with its own
//! index (docs/design/undo.md, section 4).
//!
//! Git says which files changed, by the rules of the project's `.gitignore`. Contents go in as they are on the disk:
//! no line ends or filters are converted. The project's own git folder is only read.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rustix::fs::{Access, access};
use sha2::{Digest as _, Sha256};

use super::contents::Contents;
use super::disk::{self, Found, time};
use super::git::{Own, Problem, Project, Until, in_project, init, output};
use super::sha1::blob_id;
use super::{Change, Commit, FilePath, GitMove, MAX_FILE, NoCopy, State};
use crate::paths;

/// More than this to take in at once, and capy leaves it
const MAX_FILES: usize = 20_000;
const MAX_BYTES: u64 = 500 * 1024 * 1024;
/// Repositories inside the folder
const MAX_INNER: usize = 200;
/// Ignored files that are watched by their size and time
const MAX_IGNORED: usize = 1_000;
/// More hooks than git knows
const MAX_HOOKS: usize = 200;
/// Contents that are read once more to find out whether git converted them
const MAX_CONVERTED: usize = 200;

/// Relative to the folder, as git writes it
type Name = Vec<u8>;

pub struct Store {
    own: Own,
    /// The last one
    tree: Option<String>,
    /// Files that have to be hashed although git thinks that it knows them
    again: Vec<Name>,
    /// Rights that aren't the usual ones
    modes: HashMap<Name, u32>,
    /// About how large the store is
    pub size: u64,
}

/// The files at one moment
#[derive(Debug, Clone)]
pub struct Snapshot {
    tree: Arc<str>,
    /// Those that capy has no copy of
    others: Arc<BTreeMap<Name, State>>,
    ignored: Arc<HashMap<Name, (u64, i64)>>,
    /// All that git ignores: files, and whole folders with a `/` at the end
    hidden: Arc<HashSet<Name>>,
    /// Repositories inside. What they ignore isn't in `hidden`
    inner: Arc<Vec<Name>>,
    /// Git's own folder isn't in the tree, but what is in here runs. By the whole path. None: nobody knows
    hooks: Option<Arc<BTreeMap<Name, Found>>>,
    head: Option<Head>,
    began: SystemTime,
}

impl Snapshot {
    /// For the journal
    pub fn tree(&self) -> &str {
        &self.tree
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Head {
    commit: String,
    /// Or the short name of the commit
    branch: String,
    /// How much of its log there was
    log: u64,
}

impl Snapshot {
    /// Git ignored this file, or a folder that it is in. It may have been there
    fn hid(&self, name: &[u8]) -> bool {
        let slashes = name.iter().enumerate().filter(|(_, b)| **b == b'/');
        self.hidden.contains(name) || { slashes }.any(|(at, _)| self.hidden.contains(&name[..=at]))
    }
}

/// What is different between two snapshots
#[derive(Debug, Default)]
pub struct Difference {
    pub files: Vec<Change>,
    pub ignored: Vec<FilePath>,
    pub git: Option<GitMove>,
}

fn failed(e: &io::Error) -> Problem {
    Problem::Failed(e.to_string())
}

fn names(list: &[u8]) -> impl Iterator<Item = &[u8]> {
    list.split(|b| *b == 0).filter(|name| !name.is_empty())
}

fn list(names: impl IntoIterator<Item = impl AsRef<[u8]>>) -> Vec<u8> {
    let mut list = Vec::new();
    for name in names {
        list.extend_from_slice(name.as_ref());
        list.push(0);
    }
    list
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

/// Read, write and execute, as far as they aren't what every new file has
fn unusual(meta: &Metadata) -> Option<u32> {
    let mode = meta.permissions().mode() & 0o7777;
    (!matches!(mode, 0o644 | 0o755)).then_some(mode)
}

/// An empty git folder. It is made beside its place and moved there when it is whole: a `git init` that is killed can
/// leave a lock, or a folder that has a HEAD and no objects, and no git would work in it again
fn make(dir: &Path, until: &Until) -> Result<(), Problem> {
    let new = dir.with_extension("new");
    let _ = fs::remove_dir_all(&new);
    paths::create_private_dir_all(&new).map_err(|e| failed(&e))?;
    output(init(&new), None, until)?;
    let _ = fs::remove_dir_all(dir);
    fs::rename(&new, dir).map_err(|e| failed(&e))
}

/// This is in the store while its index may still hold what only the project's git goes by. If capy ends then, however
/// it does, the next one must not trust that index
const UNFINISHED: &str = "unfinished";

impl Store {
    /// The store in `dir`, for the files in and below `own.top`. Nothing is looked at yet
    pub fn open(own: Own, until: &Until) -> Result<Self, Problem> {
        if !own.dir.join("HEAD").exists() || !own.dir.join("objects").exists() {
            make(&own.dir, until)?;
        }
        // Whatever the project's attributes say, the bytes stay as they are
        let raw = "* -text -eol -filter -ident -working-tree-encoding\n";
        let info = own.dir.join("info");
        paths::create_private_dir_all(&info).map_err(|e| failed(&e))?;
        fs::write(info.join("attributes"), raw).map_err(|e| failed(&e))?;
        // A git that was killed. No other one works here: the thread is this process's
        let _ = fs::remove_file(own.dir.join("index.lock"));
        if own.dir.join(UNFINISHED).exists() {
            Self::forget_index(&own.dir);
        }
        let mut store = Self {
            size: size_of(&own.dir.join("objects")),
            own,
            tree: None,
            again: Vec::new(),
            modes: HashMap::new(),
        };
        if store.own.dir.join("index").exists() {
            let known = output(store.git(&["ls-files", "-z"]), None, until)?;
            store.look_at_rights(names(&known));
        } else {
            store.begin_with_the_projects_index(until)?;
        }
        Ok(store)
    }

    /// Begin again without what git had noted, after something went wrong
    pub fn forget_index(dir: &Path) {
        let _ = fs::remove_file(dir.join("index.lock"));
        let _ = fs::remove_file(dir.join("index"));
    }

    fn git(&self, args: &[&str]) -> std::process::Command {
        let mut git = self.own.git();
        git.args(args);
        git
    }

    fn git_with_project(&self, args: &[&str]) -> std::process::Command {
        let mut git = self.own.git_with_project();
        git.args(args);
        git
    }

    fn path(&self, name: &[u8]) -> PathBuf {
        self.own.top.join(OsStr::from_bytes(name))
    }

    fn look_at_rights<'a>(&mut self, names: impl Iterator<Item = &'a [u8]>) {
        for name in names {
            if let Ok(meta) = fs::symlink_metadata(self.path(name)) {
                self.note_rights(name, &meta);
            }
        }
    }

    fn note_rights(&mut self, name: &[u8], meta: &Metadata) {
        match unusual(meta).filter(|_| meta.is_file()) {
            Some(mode) => self.modes.insert(name.to_vec(), mode),
            None => self.modes.remove(name),
        };
    }

    /// Git's index knows most files already, by size and time. That saves hashing them all. But the project's git may
    /// have converted what it has, so whatever could be something else than the bytes on the disk is hashed again
    fn begin_with_the_projects_index(&mut self, until: &Until) -> Result<(), Problem> {
        let Some(project) = self.own.project.clone() else {
            return Ok(());
        };
        // An index in several parts, or none
        let folder = project.index.parent().unwrap_or(&self.own.top);
        let entries = fs::read_dir(folder).into_iter().flatten().flatten();
        let is_split = |entry: fs::DirEntry| {
            let name = entry.file_name();
            name.as_bytes().starts_with(b"sharedindex")
        };
        if project.objects.is_none() || { entries }.any(is_split) {
            return Ok(());
        }
        let index = self.own.dir.join("index");
        fs::write(self.own.dir.join(UNFINISHED), "").map_err(|e| failed(&e))?;
        if copy_with_time(&project.index, &index).is_err() {
            let _ = fs::remove_file(&index);
            return Ok(());
        }
        match self.sort_out(&project, until) {
            Ok(()) => Ok(()),
            Err(Problem::Failed(why)) => {
                // Then without it
                tracing::warn!("the project's index can't be used for /undo: {why}");
                let _ = fs::remove_file(&index);
                self.again.clear();
                Ok(())
            }
            Err(problem) => Err(problem),
        }
    }

    fn sort_out(&mut self, project: &Project, until: &Until) -> Result<(), Problem> {
        let entries = output(self.git(&["ls-files", "-v", "-s", "-z"]), None, until)?;
        let mut files: HashMap<&[u8], &[u8]> = HashMap::new();
        let mut drop: BTreeSet<&[u8]> = BTreeSet::new();
        for entry in names(&entries) {
            // `H 100644 <id> 0<tab><name>`
            let mut parts = entry.splitn(2, |b| *b == b'\t');
            let (Some(about), Some(name)) = (parts.next(), parts.next()) else {
                return Err(Problem::Failed("ls-files".into()));
            };
            let about: Vec<&[u8]> = about.split(|b| *b == b' ').collect();
            let [tag, mode, id, stage] = about[..] else {
                return Err(Problem::Failed("ls-files".into()));
            };
            let is_file = matches!(mode, b"100644" | b"100755" | b"120000");
            // `H`: an ordinary entry. The others are not on the disk, or git was told not to look
            if tag == b"H" && stage == b"0" && is_file {
                files.insert(name, id);
            } else {
                drop.insert(name);
            }
        }
        let ids: HashSet<&[u8]> = files.values().copied().collect();
        let ids: Vec<u8> = ids
            .into_iter()
            .flat_map(|id| [id, b"\n"].concat())
            .collect();
        let sizes =
            self.git_with_project(&["cat-file", "--batch-check=%(objectname) %(objectsize)"]);
        let mut staged = in_project(&project.top);
        staged.args(["diff-index", "--cached", "--name-only", "-z", "HEAD"]);
        let mut attributes = in_project(&project.top);
        attributes.args(["check-attr", "-z", "--stdin"]);
        attributes.args(["filter", "ident", "working-tree-encoding"]);
        let all = list(files.keys());
        let (sizes, staged, attributes) = std::thread::scope(|scope| {
            let sizes = scope.spawn(|| output(sizes, Some(&ids), until));
            let staged = scope.spawn(|| output(staged, None, until));
            let attributes = output(attributes, Some(&all), until);
            (sizes.join(), staged.join(), attributes)
        });
        let broken = |_| Problem::Failed("a thread panicked".into());
        let (sizes, staged) = (sizes.map_err(broken)?, staged.map_err(broken)?);
        let sizes = sizes?;
        let sizes = sizes.split(|b| *b == b'\n').filter_map(|line| {
            let at = line.iter().position(|b| *b == b' ')?;
            let size: u64 = std::str::from_utf8(&line[at + 1..]).ok()?.parse().ok()?;
            Some((&line[..at], size))
        });
        let sizes: HashMap<&[u8], u64> = sizes.collect();
        // Only staged: the project can drop such a content any time. Without a commit that is all of them
        let staged = match staged {
            Ok(staged) => staged,
            Err(Problem::Failed(_)) => all.clone(),
            Err(problem) => return Err(problem),
        };
        drop.extend(names(&staged));
        let attributes = attributes?;
        let attributes: Vec<&[u8]> = attributes.split(|b| *b == 0).collect();
        for [name, _, value] in attributes.as_chunks::<3>().0 {
            if !matches!(*value, b"unspecified" | b"unset") {
                drop.insert(name);
            }
        }
        for (name, id) in &files {
            match fs::symlink_metadata(self.path(name)) {
                Ok(meta) => {
                    self.note_rights(name, &meta);
                    if sizes.get(id) != Some(&meta.len()) {
                        drop.insert(name);
                    }
                }
                // Gone. The next look will see that
                Err(_) if sizes.contains_key(id) => {}
                Err(_) => {
                    drop.insert(name);
                }
            }
        }
        self.remove(drop.iter(), until)?;
        self.again = drop.into_iter().map(<[u8]>::to_vec).collect();
        Ok(())
    }

    fn remove(
        &self,
        names: impl IntoIterator<Item = impl AsRef<[u8]>>,
        until: &Until,
    ) -> Result<(), Problem> {
        let names = list(names);
        if names.is_empty() {
            return Ok(());
        }
        let remove = self.git(&["update-index", "--force-remove", "-z", "--stdin"]);
        output(remove, Some(&names), until).map(drop)
    }

    /// How the files are now. It takes in what changed since the last time
    pub fn snapshot(&mut self, until: &Until) -> Result<Snapshot, Problem> {
        let snapshot = match self.try_snapshot(until) {
            // A file went away in this moment, or can't be read any more
            Err(Problem::Failed(why)) => {
                tracing::debug!("looking once more for /undo: {why}");
                self.try_snapshot(until)
            }
            result => result,
        }?;
        // Not before: `again` is only in memory
        let _ = fs::remove_file(self.own.dir.join(UNFINISHED));
        Ok(snapshot)
    }

    fn try_snapshot(&mut self, until: &Until) -> Result<Snapshot, Problem> {
        let began = SystemTime::now();
        // Without looking into files: what only has another time is hashed once, and git knows it then
        let changed = self.git(&["diff-files", "-z", "--name-only"]);
        let mut new = self.git(&["ls-files", "-z", "-o", "--exclude-standard"]);
        let mut ignored = self.git(&["ls-files", "-z", "-o", "-i", "--exclude-standard"]);
        ignored.args(["--directory", "--no-empty-directory"]);
        if let Some(project) = &self.own.project
            && project.exclude.exists()
        {
            let mut from = std::ffi::OsString::from("--exclude-from=");
            from.push(&project.exclude);
            new.arg(&from);
            ignored.arg(&from);
        }
        let (changed, new, ignored, head) = std::thread::scope(|scope| {
            let changed = scope.spawn(|| output(changed, None, until));
            let ignored = scope.spawn(|| output(ignored, None, until));
            let head = scope.spawn(|| self.head(until));
            let new = output(new, None, until);
            (changed.join(), new, ignored.join(), head.join())
        });
        let broken = |_| Problem::Failed("a thread panicked".into());
        let changed = changed.map_err(broken)??;
        let new = new?;
        let ignored = ignored.map_err(broken)??;
        let head = head.map_err(broken)??;

        let mut found: BTreeSet<Name> = names(&changed).map(<[u8]>::to_vec).collect();
        let in_index = found.clone();
        found.extend(self.again.iter().cloned());
        let mut inner = Vec::new();
        for name in names(&new) {
            match name.ends_with(b"/") {
                true => inner.push(name.to_vec()),
                false => {
                    found.insert(name.to_vec());
                }
            }
        }
        let repositories = Arc::new(inner.clone());
        if !inner.is_empty() {
            found.append(&mut self.files_of_repositories(inner, until)?);
        }

        let (mut take, mut gone) = (Vec::new(), Vec::new());
        let mut others = BTreeMap::new();
        let (mut bytes, mut links) = (0, HashMap::new());
        for name in found {
            let path = self.path(&name);
            let meta = match self.is_beyond_link(&name, &mut links) {
                true => None,
                false => fs::symlink_metadata(&path).ok(),
            };
            let Some(meta) = meta.filter(|meta| !meta.is_dir()) else {
                gone.extend(in_index.get(&name).cloned());
                continue;
            };
            let why = if !meta.is_file() && !meta.is_symlink() {
                Some(NoCopy::Special)
            } else if meta.len() > MAX_FILE {
                Some(NoCopy::Large)
            } else if meta.is_file() && access(&path, Access::READ_OK).is_err() {
                Some(NoCopy::Unreadable)
            } else {
                None
            };
            if let Some(why) = why {
                let (size, time) = (meta.len(), time(&meta));
                gone.extend(in_index.get(&name).cloned());
                others.insert(name, State::Other { why, size, time });
                continue;
            }
            bytes += meta.len();
            self.note_rights(&name, &meta);
            take.push(name);
        }
        if take.len() > MAX_FILES || bytes > MAX_BYTES {
            return Err(Problem::TooLarge);
        }
        self.remove(&gone, until)?;
        if !take.is_empty() {
            let mut add = self.git(&["update-index", "--add", "--remove", "--replace"]);
            add.args(["-z", "--stdin"]);
            output(add, Some(&list(&take)), until)?;
            self.size += bytes;
        }
        self.again.clear();
        if !take.is_empty() || !gone.is_empty() || self.tree.is_none() {
            // Contents that only the project has are no reason to stop
            let tree = self.git_with_project(&["write-tree", "--missing-ok"]);
            self.tree = Some(text(&output(tree, None, until)?));
        }
        let tree = self.tree.clone().unwrap_or_default();
        Ok(Snapshot {
            tree: tree.into(),
            others: Arc::new(others),
            ignored: Arc::new(self.sizes_of(names(&ignored))),
            inner: repositories,
            hidden: Arc::new(names(&ignored).map(<[u8]>::to_vec).collect()),
            hooks: self.hooks().map(Arc::new),
            head,
            began,
        })
    }

    /// All of them or none: one that is only missing here would look like one that a command made
    fn hooks(&mut self) -> Option<BTreeMap<Name, Found>> {
        let dir = self.own.project.as_ref()?.hooks.clone()?;
        let mut hooks = BTreeMap::new();
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(hooks),
            Err(_) => return None,
        };
        for entry in entries {
            let path = entry.ok()?.path();
            // git's examples don't run
            if path.extension() == Some(OsStr::new("sample")) {
                continue;
            }
            if hooks.len() == MAX_HOOKS {
                return None;
            }
            if let Some(found) = disk::look(&path) {
                let name = path.as_os_str().as_bytes();
                if let Ok(meta) = fs::symlink_metadata(&path) {
                    self.note_rights(name, &meta);
                }
                hooks.insert(name.to_vec(), found);
            }
        }
        Some(hooks)
    }

    fn sizes_of<'a>(&self, names: impl Iterator<Item = &'a [u8]>) -> HashMap<Name, (u64, i64)> {
        let files = names.filter(|name| !name.ends_with(b"/") && !name.ends_with(b".DS_Store"));
        let files = files.take(MAX_IGNORED).filter_map(|name| {
            let meta = fs::symlink_metadata(self.path(name)).ok()?;
            Some((name.to_vec(), (meta.len(), time(&meta))))
        });
        files.collect()
    }

    /// Git sees a submodule, or a repository inside, as one thing. These are the files in it, by its own `.gitignore`
    fn files_of_repositories(
        &self,
        mut inner: Vec<Name>,
        until: &Until,
    ) -> Result<BTreeSet<Name>, Problem> {
        let mut files = BTreeSet::new();
        let mut known = self.git(&["ls-files", "-z", "--"]);
        known.args(inner.iter().map(|name| {
            let mut only = std::ffi::OsString::from(":(literal)");
            only.push(OsStr::from_bytes(name));
            only
        }));
        let known = output(known, None, until)?;
        let known: HashSet<&[u8]> = names(&known).collect();
        let mut looked = 0;
        while let Some(folder) = inner.pop() {
            looked += 1;
            if looked > MAX_INNER {
                return Err(Problem::TooLarge);
            }
            let path = self.path(&folder);
            let mut own = self.own.clone();
            own.top = path;
            let mut git = own.git();
            git.env("GIT_INDEX_FILE", self.own.dir.join("none"));
            git.args(["ls-files", "-z", "-o", "--exclude-standard"]);
            let list = output(git, None, until)?;
            for name in names(&list) {
                let name = [&folder[..], name].concat();
                if name.ends_with(b"/") {
                    // Not itself again, when it holds nothing that git would show
                    if name.len() > folder.len() {
                        inner.push(name);
                    }
                } else if !known.contains(&name[..]) {
                    files.insert(name);
                }
            }
        }
        Ok(files)
    }

    /// Whether a folder on the way to it is a link by now
    fn is_beyond_link(&self, name: &[u8], links: &mut HashMap<Name, bool>) -> bool {
        let Some(at) = name.iter().rposition(|b| *b == b'/') else {
            return false;
        };
        let folder = &name[..at];
        if let Some(known) = links.get(folder) {
            return *known;
        }
        let meta = fs::symlink_metadata(self.path(folder));
        let is_link = meta.is_ok_and(|meta| meta.is_symlink());
        let is = is_link || self.is_beyond_link(folder, links);
        links.insert(folder.to_vec(), is);
        is
    }

    fn head(&self, until: &Until) -> Result<Option<Head>, Problem> {
        let Some(project) = &self.own.project else {
            return Ok(None);
        };
        let mut ask = in_project(&project.top);
        ask.args(["rev-parse", "HEAD", "--abbrev-ref", "HEAD"]);
        let answer = match output(ask, None, until) {
            Ok(answer) => text(&answer),
            // No commit yet
            Err(Problem::Failed(_)) => return Ok(None),
            Err(problem) => return Err(problem),
        };
        let mut lines = answer.lines();
        let commit = lines.next().unwrap_or_default().to_string();
        let branch = match lines.next() {
            None | Some("HEAD") => short(&commit),
            Some(branch) => branch.to_string(),
        };
        Ok(Some(Head {
            commit,
            branch,
            log: fs::metadata(&project.log).map_or(0, |meta| meta.len()),
        }))
    }

    /// Everything that is different
    pub fn difference(
        &self,
        before: &Snapshot,
        after: &Snapshot,
        contents: &Contents,
        until: &Until,
    ) -> Result<Difference, Problem> {
        let mut files = self.trees(&before.tree, &after.tree, until)?;
        for name in before.others.keys().chain(after.others.keys()) {
            let (was, is) = (before.others.get(name), after.others.get(name));
            if was == is {
                files.remove(name);
                continue;
            }
            let change = files.entry(name.clone()).or_default();
            for (state, other) in [(&mut change.0, was), (&mut change.1, is)] {
                if let Some(other) = other {
                    *state = Some(other.clone());
                }
            }
        }
        let (had, has) = match (&before.hooks, &after.hooks) {
            (Some(had), Some(has)) => (&**had, &**has),
            _ => (&BTreeMap::new(), &BTreeMap::new()),
        };
        for name in had.keys().chain(has.keys()) {
            let (was, is) = (had.get(name), has.get(name));
            let state = |found: Option<&Found>| found.map(|found| found.state.clone());
            if state(was) == state(is) {
                continue;
            }
            for found in [was, is].into_iter().flatten() {
                if found.state.id().is_some()
                    && let Err(e) = contents.keep(&found.content)
                {
                    tracing::warn!("couldn't keep a hook for /undo: {e}");
                }
            }
            files.insert(name.clone(), (state(was), state(is)));
        }
        let git = self.moved(before, after, until)?;
        let (git, moved) = git.map_or((None, HashMap::new()), |(git, moved)| (Some(git), moved));
        let mut converted = 0;
        let ids_before: HashSet<String> = files
            .values()
            .filter_map(|(before, _)| Some(before.as_ref()?.id()?.to_string()))
            .collect();
        let nothing_went = files.values().all(|(_, after)| after.is_some());
        // They may have ignored less since then
        let is_rule = |(name, (was, _)): (&Name, &(Option<State>, _))| {
            let folder = name.strip_suffix(b".gitignore").filter(|_| was.is_some());
            folder.map(<[u8]>::to_vec)
        };
        let rules: Vec<Name> = files.iter().filter_map(is_rule).collect();
        let in_repository = |name: &[u8]| {
            let is_in = |folders: &[Name]| folders.iter().any(|folder| name.starts_with(folder));
            is_in(&before.inner) && is_in(&rules)
        };
        let mut everything = None;
        let mut times = None;
        let mut changes = Vec::new();
        for (name, (was, is)) in files {
            let path = self.path(&name);
            let by_git = moved.get(&name).is_some_and(|by_git| {
                let pairs = [(&is, &by_git.1), (&was, &by_git.0)];
                pairs.into_iter().all(|(on_disk, in_git)| {
                    on_disk == in_git || is_converted(on_disk, in_git, contents, &mut converted)
                })
            });
            let meta = is.as_ref().and_then(|_| fs::symlink_metadata(&path).ok());
            let is_older = |time: i64| {
                let began = before.began.duration_since(SystemTime::UNIX_EPOCH);
                let began = began.unwrap_or_default().as_nanos() as i64;
                // Some disks only count in two seconds
                time < began.saturating_sub(2_000_000_000)
            };
            let was = match was {
                None if is.is_some() && (before.hid(&name) || in_repository(&name)) => {
                    let changed = meta.as_ref().map(|meta| {
                        let changed = meta.ctime().saturating_mul(1_000_000_000);
                        changed.saturating_add(meta.ctime_nsec())
                    });
                    if changed.is_some_and(is_older) {
                        // The command only made git see it
                        continue;
                    }
                    Some(State::Other {
                        why: NoCopy::Ignored,
                        size: 0,
                        time: 0,
                    })
                }
                was => was,
            };
            // A file that is older than the command and wasn't here: it was moved in from another folder, or was in one
            // that couldn't be read
            let came = is.as_ref().and_then(State::id).is_some_and(|id| {
                let born = meta.as_ref().and_then(|meta| meta.created().ok());
                let born = born.and_then(|born| born.duration_since(SystemTime::UNIX_EPOCH).ok());
                // When something went away, it may be that, with another name
                let born = born.filter(|_| was.is_none() && nothing_went);
                let born = born.filter(|born| is_older(born.as_nanos() as i64));
                let is_old = meta.as_ref().is_some_and(|meta| is_older(time(meta)));
                if by_git || !(is_old || born.is_some()) || ids_before.contains(id) {
                    return false;
                }
                let known = everything.get_or_insert_with(|| self.entries(&before.tree, until));
                if known.iter().any(|(_, known)| known == id) {
                    return false;
                }
                // On a Mac a copy can have the time of what it was made from, and another content by now. A time without
                // fractions says nothing: all files of an archive have the same. Elsewhere copies have a time of their
                // own, and files that were made at once can have the same
                let born = born.filter(|born| born.subsec_nanos() > 0);
                let is_copy = cfg!(target_os = "macos")
                    && !is_old
                    && born.is_some_and(|born| {
                        let times = times.get_or_insert_with(|| self.times_of(known));
                        times.contains(&born)
                    });
                !is_copy
            });
            let mode = was.as_ref().and_then(|_| self.modes.get(&name).copied());
            changes.push(Change {
                path: FilePath(path),
                before: was,
                after: is,
                mode,
                by_git,
                came,
                theirs: false,
            });
        }
        let mut ignored = Vec::new();
        for (name, was) in before.ignored.iter() {
            // It may only have become one that isn't ignored
            let path = self.path(name);
            let now = fs::symlink_metadata(&path).ok();
            let now = now.map(|meta| (meta.len(), time(&meta)));
            if after.ignored.get(name) != Some(was) && now != Some(*was) {
                ignored.push(FilePath(path));
            }
        }
        ignored.sort();
        Ok(Difference {
            files: changes,
            ignored,
            git,
        })
    }

    /// The files between a tree of an earlier process and now
    pub fn changes_since(
        &self,
        tree: &str,
        now: &Snapshot,
        until: &Until,
    ) -> Result<Vec<Change>, Problem> {
        let files = self.trees(tree, &now.tree, until)?;
        let change = |(name, (before, after)): (Name, _)| Change {
            path: FilePath(self.path(&name)),
            before,
            after,
            ..Change::default()
        };
        Ok(files.into_iter().map(change).collect())
    }

    /// For each of these trees: its files that are something else now, as they were
    pub fn changed_since(
        &self,
        trees: &BTreeSet<String>,
        now: &Snapshot,
        until: &Until,
    ) -> Result<HashMap<String, Vec<(FilePath, State)>>, Problem> {
        let mut all = HashMap::new();
        for tree in trees {
            let files = self.trees(tree, &now.tree, until)?;
            let was = |(name, (was, _)): (Name, Pair)| Some((FilePath(self.path(&name)), was?));
            all.insert(tree.clone(), files.into_iter().filter_map(was).collect());
        }
        Ok(all)
    }

    fn trees(&self, a: &str, b: &str, until: &Until) -> Result<BTreeMap<Name, Pair>, Problem> {
        if a == b {
            return Ok(BTreeMap::new());
        }
        // It comes from the journal
        if !a.bytes().chain(b.bytes()).all(|b| b.is_ascii_hexdigit()) {
            return Err(Problem::Failed("not a tree".into()));
        }
        let diff = self.git_with_project(&["diff-tree", "-r", "-z", "--no-renames", a, b]);
        let diff = output(diff, None, until)?;
        let mut files = BTreeMap::new();
        let mut parts = names(&diff);
        while let (Some(about), Some(name)) = (parts.next(), parts.next()) {
            // `:100644 100755 <id> <id> M`
            let about = text(about);
            let words: Vec<&str> = about.trim_start_matches(':').split(' ').collect();
            let [mode, new_mode, id, new_id, _] = words[..] else {
                return Err(Problem::Failed("diff-tree".into()));
            };
            files.insert(name.to_vec(), (state(mode, id), state(new_mode, new_id)));
        }
        Ok(files)
    }

    /// The files of a tree, each with the name of its content
    fn entries(&self, tree: &str, until: &Until) -> Vec<(Name, String)> {
        let all = self.git_with_project(&["ls-tree", "-r", "-z", tree]);
        let Ok(all) = output(all, None, until) else {
            return Vec::new();
        };
        let entry = |entry: &[u8]| {
            // `100644 blob <id><tab><name>`
            let at = entry.iter().position(|b| *b == b'\t')?;
            let id = entry[..at].split(|b| *b == b' ').nth(2)?;
            Some((entry[at + 1..].to_vec(), text(id)))
        };
        names(&all).filter_map(entry).collect()
    }

    /// When these files were made and last written, as far as they are there
    fn times_of(&self, files: &[(Name, String)]) -> HashSet<Duration> {
        let metas = files.iter();
        let metas = metas.filter_map(|(name, _)| fs::symlink_metadata(self.path(name)).ok());
        let times = metas.flat_map(|meta| [meta.created().ok(), meta.modified().ok()]);
        let since = |time: SystemTime| time.duration_since(SystemTime::UNIX_EPOCH).ok();
        times.flatten().filter_map(since).collect()
    }

    /// Whether the user's commits or branch changed, and the files that git itself changed for that
    fn moved(
        &self,
        before: &Snapshot,
        after: &Snapshot,
        until: &Until,
    ) -> Result<Option<Moved>, Problem> {
        let Some(is) = &after.head else {
            return Ok(None);
        };
        if before.head.as_ref() == Some(is) {
            return Ok(None);
        }
        let project = self.own.project.as_ref();
        let log = project.and_then(|project| fs::read(&project.log).ok());
        let was = before.head.as_ref();
        let had = was.map_or(0, |was| was.log) as usize;
        let new = log.as_ref().and_then(|log| log.get(had..));
        let (commits, only_commits) = commits_in(new.unwrap_or_default());
        let from = was.map(|was| was.branch.clone());
        let moved = GitMove {
            to: is.branch.clone(),
            from: from.unwrap_or_else(|| is.branch.clone()),
            moved: !only_commits,
            commits,
        };
        let mut files = HashMap::new();
        if let Some(was) = was.filter(|was| was.commit != is.commit && !only_commits) {
            files.extend(self.trees(&was.commit, &is.commit, until)?);
        }
        Ok(Some((moved, files)))
    }
}

/// The bytes on the disk are another form of what git has: other line ends, or a file that git-lfs keeps elsewhere
fn is_converted(
    on_disk: &Option<State>,
    in_git: &Option<State>,
    contents: &Contents,
    count: &mut usize,
) -> bool {
    let (Some(State::File { id: raw, .. }), Some(State::File { id, .. })) = (on_disk, in_git)
    else {
        return false;
    };
    *count += 1;
    if *count > MAX_CONVERTED {
        return false;
    }
    let Ok(content) = contents.get(raw) else {
        return false;
    };
    let mut unix = Vec::with_capacity(content.len());
    for (at, byte) in content.iter().enumerate() {
        if *byte != b'\r' || content.get(at + 1) != Some(&b'\n') {
            unix.push(*byte);
        }
    }
    blob_id(&unix) == *id || blob_id(pointer(&content).as_bytes()) == *id
}

/// What git-lfs puts into the repository in place of a content
fn pointer(content: &[u8]) -> String {
    let hash = Sha256::digest(content);
    let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{hash}\nsize {}\n",
        content.len()
    )
}

/// Where git went, and what it changed for that
type Moved = (GitMove, HashMap<Name, Pair>);

type Pair = (Option<State>, Option<State>);

fn state(mode: &str, id: &str) -> Option<State> {
    let id = id.to_string();
    match mode {
        "100644" => Some(State::File { id, x: false }),
        "100755" => Some(State::File { id, x: true }),
        "120000" => Some(State::Link { id }),
        // Nothing, or a submodule
        _ => None,
    }
}

fn short(commit: &str) -> String {
    commit.get(..7).unwrap_or(commit).to_string()
}

/// The new lines of a log of HEAD: the commits that were made, and whether that is all that happened. Without a line
/// nobody knows
fn commits_in(log: &[u8]) -> (Vec<Commit>, bool) {
    let mut commits: Vec<(String, Commit)> = Vec::new();
    let mut only_commits = !log.is_empty();
    for line in log.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
        // `<before> <after> A Name <mail> 1700000000 +0100<tab>commit (amend): Title`
        let line = String::from_utf8_lossy(line);
        let (about, what) = line.split_once('\t').unwrap_or((&line, ""));
        let mut ids = about.split(' ');
        let (before, after) = (ids.next().unwrap_or(""), ids.next().unwrap_or(""));
        // `git stash` and `git reset` stay where they are, but say something
        if before == after {
            continue;
        }
        let (how, title) = what.split_once(": ").unwrap_or((what, ""));
        if !matches!(how, "commit" | "commit (initial)" | "commit (amend)") {
            only_commits = false;
            continue;
        }
        if how == "commit (amend)" {
            commits.retain(|(id, _)| id != before);
        }
        let commit = Commit {
            id: short(after),
            title: title.to_string(),
        };
        commits.push((after.to_string(), commit));
    }
    let commits = commits.into_iter().map(|(_, commit)| commit).collect();
    (commits, only_commits)
}

/// Git compares the index's time with those of the files, so the copy needs the same one
fn copy_with_time(from: &Path, to: &Path) -> io::Result<()> {
    let time = fs::metadata(from)?.modified()?;
    let content = fs::read(from)?;
    paths::replace_private(to, &content)?;
    fs::File::options().write(true).open(to)?.set_modified(time)
}

fn size_of(dir: &Path) -> u64 {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    let sizes = entries.map(|entry| match entry.metadata() {
        Ok(meta) if meta.is_dir() => size_of(&entry.path()),
        Ok(meta) => meta.blocks() * 512,
        Err(_) => 0,
    });
    sizes.sum()
}

#[cfg(test)]
#[path = "store_tests.rs"]
pub mod tests;
