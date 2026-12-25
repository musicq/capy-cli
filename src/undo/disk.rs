//! Looking at files, and putting them back one by one.
//!
//! Nothing here overwrites a file. A new file is written next to its place and changes places with the old one, in one
//! step of the file system. Then capy looks what it got: if that isn't what it expected, because somebody saved the
//! file in the same moment, it changes them back.

use std::fs::{self, Permissions};
use std::io::{self, ErrorKind, Write as _};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{CWD, RenameFlags, renameat_with};

use super::sha1::blob_id;
use super::{FilePath, MAX_FILE, NoCopy, State, Why};

/// The beginning of the names of files that are about to take their place
pub const TEMP: &str = ".capy-undo-";

/// A file as it is now
pub struct Found {
    pub state: State,
    /// Unless the state says that there is no copy
    pub content: Vec<u8>,
    pub mode: Option<u32>,
}

/// What is at this path. None: nothing, or a folder
pub fn look(path: &Path) -> Option<Found> {
    let no_copy = |why, meta: Option<&fs::Metadata>| {
        let (size, time) = meta.map_or((0, 0), |meta| (meta.len(), time(meta)));
        let state = State::Other { why, size, time };
        Some(Found {
            state,
            content: Vec::new(),
            mode: None,
        })
    };
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return None;
        }
        Err(_) => return no_copy(NoCopy::Unreadable, None),
    };
    let kind = meta.file_type();
    if kind.is_dir() {
        return None;
    }
    if kind.is_symlink() {
        let Ok(target) = fs::read_link(path) else {
            return no_copy(NoCopy::Unreadable, Some(&meta));
        };
        let content = target.into_os_string().into_vec();
        let id = blob_id(&content);
        return Some(Found {
            state: State::Link { id },
            content,
            mode: None,
        });
    }
    if !kind.is_file() {
        return no_copy(NoCopy::Special, Some(&meta));
    }
    if meta.len() > MAX_FILE {
        return no_copy(NoCopy::Large, Some(&meta));
    }
    let Ok(content) = fs::read(path) else {
        return no_copy(NoCopy::Unreadable, Some(&meta));
    };
    let mode = meta.permissions().mode() & 0o7777;
    let state = State::File {
        id: blob_id(&content),
        x: mode & 0o100 != 0,
    };
    Some(Found {
        state,
        content,
        mode: Some(mode),
    })
}

pub fn state(path: &Path) -> Option<State> {
    look(path).map(|found| found.state)
}

/// In nanoseconds
pub fn time(meta: &fs::Metadata) -> i64 {
    meta.mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec())
}

/// The file that a program means which writes to `path`: absolute, and through links. None if nobody can say
pub fn resolve(path: &Path) -> Option<FilePath> {
    let mut path = std::path::absolute(path).ok()?;
    // A link to a file that isn't there yet leads there too
    for _ in 0..40 {
        path = plain(&path)?;
        match fs::read_link(&path) {
            Ok(target) => path = path.parent()?.join(target),
            // The name as it is on the disk, where `A.rs` and `a.rs` can be the same file
            Err(_) => return Some(FilePath(path.canonicalize().unwrap_or(path))),
        }
    }
    None
}

/// The same place without links in the folders. Folders that don't exist have none
fn plain(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?;
    let parent = path.parent()?;
    if let Ok(parent) = parent.canonicalize() {
        return Some(parent.join(name));
    }
    let mut missing = Vec::new();
    let mut above = parent;
    let mut found = loop {
        if let Ok(found) = above.canonicalize() {
            break found;
        }
        missing.push(above.components().next_back()?);
        above = above.parent()?;
    };
    for component in missing.into_iter().rev() {
        match component {
            Component::ParentDir => {
                found.pop();
            }
            Component::Normal(name) => found.push(name),
            _ => {}
        }
    }
    Some(found.join(name))
}

/// Whether the folders of this path are what they were: no link among them, and no file. What isn't there can be made
fn folders_are_plain(path: &Path) -> bool {
    let above = path.ancestors().skip(1);
    let first = above
        .into_iter()
        .find(|dir| fs::symlink_metadata(dir).is_ok());
    first.is_some_and(|dir| {
        dir.is_dir() && dir.canonicalize().is_ok_and(|canonical| canonical == dir)
    })
}

/// A file that will be at `to` afterwards, or nothing
pub struct Target<'a> {
    pub state: &'a State,
    pub content: &'a [u8],
    /// For a file that isn't there now. One that is there keeps its own
    pub mode: Option<u32>,
}

/// Bring `path` from the state `from` to another one, or don't touch it. The content that goes has to be safe already.
/// Returns the rights of the file that was there
pub fn put(path: &Path, from: Option<&State>, to: Option<&Target>) -> Result<Option<u32>, Why> {
    let failed = |e: io::Error| Why::Failed(reason(&e));
    if !folders_are_plain(path) {
        return Err(Why::InTheWay);
    }
    let now = look(path);
    if now.as_ref().map(|now| &now.state) != from {
        return Err(Why::Changed);
    }
    let had = now.and_then(|now| now.mode);
    let Some(to) = to else {
        return match from {
            Some(from) => remove(path, from).map(|()| had),
            None => Ok(None),
        };
    };
    let dir = path.parent().ok_or(Why::InTheWay)?;
    fs::create_dir_all(dir).map_err(failed)?;
    if from.is_none() {
        // Folders without a file in them are in no record
        remove_empty(path);
        if fs::symlink_metadata(path).is_ok() {
            return Err(Why::InTheWay);
        }
    }
    let temp = Temp::write(dir, to, had.or(to.mode)).map_err(failed)?;
    match from {
        None => temp.take_free_place(path)?,
        Some(from) => temp.change_places(path, from)?,
    }
    Ok(had)
}

fn remove(path: &Path, from: &State) -> Result<(), Why> {
    let dir = path.parent().ok_or(Why::InTheWay)?;
    // Out of the way first: then nobody writes to it by its name any more
    let aside = Temp(temp_name(dir));
    rename(path, &aside.0, Way::Free).map_err(|e| match e.kind() {
        ErrorKind::NotFound => Why::Changed,
        _ => Why::Failed(reason(&e)),
    })?;
    aside.check(path, from, false)
}

/// Folders in this one that hold nothing, and itself
pub fn remove_empty(dir: &Path) {
    let is_dir = |path: &Path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    if !is_dir(dir) {
        return;
    }
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if !is_dir(&entry.path()) {
            return;
        }
        remove_empty(&entry.path());
    }
    let _ = fs::remove_dir(dir);
}

/// The folders above `path` that are empty now, as far as `root`, which stays
pub fn remove_empty_above(path: &Path, root: &Path) {
    let above = path.ancestors().skip(1);
    for dir in above.take_while(|dir| *dir != root && dir.starts_with(root)) {
        if fs::remove_dir(dir).is_err() {
            return;
        }
    }
}

/// A file with a name of capy's own. It goes when this does
struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn temp_name(dir: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = crate::thread::now_ms();
    dir.join(format!("{TEMP}{}-{now:x}-{n}", std::process::id()))
}

impl Temp {
    fn write(dir: &Path, to: &Target, mode: Option<u32>) -> io::Result<Self> {
        let path = temp_name(dir);
        match to.state {
            State::Link { .. } => {
                symlink(std::ffi::OsStr::from_bytes(to.content), &path)?;
                Ok(Self(path))
            }
            State::Other { .. } => Err(io::Error::other("there is no copy of it")),
            State::File { x, .. } => {
                let mode = mode.unwrap_or(0o644);
                let mode = match x {
                    true => mode | 0o100 | ((mode & 0o044) >> 2),
                    false => mode & !0o111,
                };
                let mut options = fs::OpenOptions::new();
                let mut file = options
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)?;
                let temp = Self(path);
                file.write_all(to.content)?;
                file.set_permissions(Permissions::from_mode(mode))?;
                rustix::fs::fsync(&file)?;
                Ok(temp)
            }
        }
    }

    fn take_free_place(self, path: &Path) -> Result<(), Why> {
        rename(&self.0, path, Way::Free).map_err(|e| match e.kind() {
            ErrorKind::AlreadyExists => Why::InTheWay,
            _ => Why::Failed(reason(&e)),
        })
    }

    fn change_places(self, path: &Path, from: &State) -> Result<(), Why> {
        match rename(&self.0, path, Way::Exchange) {
            Ok(()) => self.check(path, from, true),
            // This file system can't. Then there is a moment in which a change isn't noticed
            Err(e) if cannot(&e) => match state(path).as_ref() == Some(from) {
                true => fs::rename(&self.0, path).map_err(|e| Why::Failed(reason(&e))),
                false => Err(Why::Changed),
            },
            Err(e) if e.kind() == ErrorKind::NotFound => Err(Why::Changed),
            Err(e) => Err(Why::Failed(reason(&e))),
        }
    }

    /// This is now what was at `path`. If it isn't what it should have been, it goes back there
    fn check(self, path: &Path, expected: &State, exchanged: bool) -> Result<(), Why> {
        if state(&self.0).as_ref() == Some(expected) {
            return Ok(());
        }
        let way = if exchanged { Way::Exchange } else { Way::Free };
        if rename(&self.0, path, way).is_err() {
            // Whatever it is, it isn't capy's. It keeps its odd name
            let kept = self.0.display().to_string();
            std::mem::forget(self);
            return Err(Why::Failed(format!("somebody changed it, see {kept}")));
        }
        Err(Why::Changed)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Way {
    /// Fails if there is something
    Free,
    /// Both keep existing
    Exchange,
}

fn cannot(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::Unsupported | ErrorKind::InvalidInput)
        || e.raw_os_error() == Some(rustix::io::Errno::NOSYS.raw_os_error())
}

fn rename(from: &Path, to: &Path, way: Way) -> io::Result<()> {
    let flags = match way {
        Way::Free => RenameFlags::NOREPLACE,
        Way::Exchange => RenameFlags::EXCHANGE,
    };
    let renamed = renameat_with(CWD, from, CWD, to, flags).map_err(io::Error::from);
    match renamed {
        Err(e) if way == Way::Free && cannot(&e) => {
            if fs::symlink_metadata(to).is_ok() {
                return Err(ErrorKind::AlreadyExists.into());
            }
            fs::rename(from, to)
        }
        renamed => renamed,
    }
}

/// `permission denied`, without the number
pub fn reason(e: &io::Error) -> String {
    let text = e.to_string();
    let text = text.split(" (os error").next().unwrap_or_default();
    let mut chars = text.chars();
    let first = chars.next().map(|c| c.to_ascii_lowercase());
    first.into_iter().chain(chars).collect()
}

/// After a crash: take away what never got to its place, next to this file. Only what `known` knows, as everything else
/// may be somebody's only copy
pub fn clean(path: &Path, known: impl Fn(&State) -> bool) {
    let entries = path.parent().and_then(|dir| fs::read_dir(dir).ok());
    for entry in entries.into_iter().flatten().flatten() {
        if entry.file_name().as_bytes().starts_with(TEMP.as_bytes())
            && state(&entry.path()).as_ref().is_some_and(&known)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
#[path = "disk_tests.rs"]
mod tests;
