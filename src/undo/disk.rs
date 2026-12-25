//! Looking at files, and putting them back one by one.
//!
//! Nothing here overwrites a file. A new file is written next to its place and changes places with the old one, in one
//! step of the file system. Then capy looks what it got: if that isn't what it expected, because somebody saved the
//! file in the same moment, it changes them back.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, RenameFlags, Stat, mkdirat, openat, readlinkat, renameat,
    renameat_with, statat, symlinkat, unlinkat,
};
use rustix::io::Errno;

use super::sha1::blob_id;
use super::{FilePath, MAX_FILE, NoCopy, State, Why};
use crate::sandbox::files::path_of;

/// The beginning of the names of files that are about to take their place
pub const TEMP: &str = ".capy-undo-";

/// A file as it is now
#[derive(Debug)]
pub struct Found {
    pub state: State,
    /// Unless the state says that there is no copy
    pub content: Vec<u8>,
    pub mode: Option<u32>,
}

/// What is at this path. None: nothing, or a folder
pub fn look(path: &Path) -> Option<Found> {
    look_in(CWD, path)
}

fn look_in(dir: BorrowedFd, name: &Path) -> Option<Found> {
    let no_copy = |why, stat: Option<&Stat>| {
        let (size, time) = stat.map_or((0, 0), |stat| (stat.st_size as u64, stat_time(stat)));
        let state = State::Other { why, size, time };
        Some(Found {
            state,
            content: Vec::new(),
            mode: None,
        })
    };
    let stat = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT | Errno::NOTDIR) => return None,
        Err(_) => return no_copy(NoCopy::Unreadable, None),
    };
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => return None,
        FileType::Symlink => {
            let Ok(target) = readlinkat(dir, name, Vec::new()) else {
                return no_copy(NoCopy::Unreadable, Some(&stat));
            };
            let content = target.into_bytes();
            let id = blob_id(&content);
            return Some(Found {
                state: State::Link { id },
                content,
                mode: None,
            });
        }
        FileType::RegularFile => {}
        _ => return no_copy(NoCopy::Special, Some(&stat)),
    }
    if stat.st_size as u64 > MAX_FILE {
        return no_copy(NoCopy::Large, Some(&stat));
    }
    // It may be something else by now: a pipe would never end
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let content = openat(dir, name, flags, Mode::empty())
        .map_err(io::Error::from)
        .and_then(|file| {
            let mut content = Vec::new();
            File::from(file)
                .take(MAX_FILE + 1)
                .read_to_end(&mut content)?;
            Ok(content)
        });
    let Ok(content) = content else {
        return no_copy(NoCopy::Unreadable, Some(&stat));
    };
    if content.len() as u64 > MAX_FILE {
        return no_copy(NoCopy::Large, Some(&stat));
    }
    let mode = Mode::from_raw_mode(stat.st_mode).bits() as u32;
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

/// The same
#[allow(clippy::unnecessary_cast)] // The types are others on other systems
fn stat_time(stat: &Stat) -> i64 {
    (stat.st_mtime as i64)
        .saturating_mul(1_000_000_000)
        .saturating_add(stat.st_mtime_nsec as i64)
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

/// A folder that is held open. A command that still runs could put a link in its place at any moment, to somewhere that is
/// closed to it. So everything is done in the folder that was looked at, and not by its path
struct Folder(File);

impl Folder {
    /// None: it isn't there. It has to be what it was: no link on the way, and no file
    fn open(path: &Path) -> Result<Option<Self>, Why> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let folder = match rustix::fs::open(path, flags, Mode::empty()) {
            Ok(folder) => File::from(folder),
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::NOTDIR | Errno::LOOP) => return Err(Why::InTheWay),
            Err(e) => return Err(Why::Failed(reason(&e.into()))),
        };
        let real = path_of(&folder).map_err(|e| Why::Failed(reason(&e)))?;
        match real == path {
            true => Ok(Some(Self(folder))),
            false => Err(Why::InTheWay),
        }
    }

    /// Make it, and those above it that are missing
    fn make(path: &Path) -> Result<Self, Why> {
        if let Some(folder) = Self::open(path)? {
            return Ok(folder);
        }
        let (Some(above), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(Why::InTheWay);
        };
        let above = Self::make(above)?;
        match mkdirat(&above.0, name, Mode::from_raw_mode(0o777)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(Why::Failed(reason(&e.into()))),
        }
        Self::open(path)?.ok_or(Why::InTheWay)
    }

    fn look(&self, name: &OsStr) -> Option<Found> {
        look_in(self.0.as_fd(), Path::new(name))
    }

    fn rename(&self, from: &OsStr, to: &OsStr, way: Way) -> io::Result<()> {
        let flags = match way {
            Way::Free => RenameFlags::NOREPLACE,
            Way::Exchange => RenameFlags::EXCHANGE,
        };
        let renamed = renameat_with(&self.0, from, &self.0, to, flags).map_err(io::Error::from);
        match renamed {
            Err(e) if way == Way::Free && cannot(&e) => {
                if statat(&self.0, to, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
                    return Err(ErrorKind::AlreadyExists.into());
                }
                Ok(renameat(&self.0, from, &self.0, to)?)
            }
            renamed => renamed,
        }
    }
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
    let (Some(above), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(Why::InTheWay);
    };
    let folder = Folder::open(above)?;
    let now = folder.as_ref().and_then(|folder| folder.look(name));
    if now.as_ref().map(|now| &now.state) != from {
        return Err(Why::Changed);
    }
    let had = now.and_then(|now| now.mode);
    let Some(to) = to else {
        return match (from, folder) {
            (Some(from), Some(folder)) => remove(&folder, name, from, above).map(|()| had),
            _ => Ok(None),
        };
    };
    let folder = match folder {
        Some(folder) => folder,
        None => Folder::make(above)?,
    };
    if from.is_none() {
        // Folders without a file in them are in no record
        remove_empty(path);
        if statat(&folder.0, name, AtFlags::SYMLINK_NOFOLLOW).is_ok() {
            return Err(Why::InTheWay);
        }
    }
    let temp =
        Temp::write(&folder, above, to, had.or(to.mode)).map_err(|e| Why::Failed(reason(&e)))?;
    match from {
        None => temp.take_free_place(name)?,
        Some(from) => temp.change_places(name, from)?,
    }
    Ok(had)
}

fn remove(folder: &Folder, name: &OsStr, from: &State, shown: &Path) -> Result<(), Why> {
    // Out of the way first: then nobody writes to it by its name any more
    let aside = Temp {
        folder,
        name: temp_name(),
        shown,
    };
    folder
        .rename(name, &aside.name, Way::Free)
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => Why::Changed,
            _ => Why::Failed(reason(&e)),
        })?;
    aside.check(name, from, false)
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
struct Temp<'a> {
    folder: &'a Folder,
    name: OsString,
    /// The folder, for the user
    shown: &'a Path,
}

impl Drop for Temp<'_> {
    fn drop(&mut self) {
        let _ = unlinkat(&self.folder.0, &self.name, AtFlags::empty());
    }
}

fn temp_name() -> OsString {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let now = crate::thread::now_ms();
    format!("{TEMP}{}-{now:x}-{n}", std::process::id()).into()
}

impl<'a> Temp<'a> {
    fn write(
        folder: &'a Folder,
        shown: &'a Path,
        to: &Target,
        mode: Option<u32>,
    ) -> io::Result<Self> {
        let name = temp_name();
        let temp = |name| Self {
            folder,
            name,
            shown,
        };
        match to.state {
            State::Link { .. } => {
                symlinkat(OsStr::from_bytes(to.content), &folder.0, &name)?;
                Ok(temp(name))
            }
            State::Other { .. } => Err(io::Error::other("there is no copy of it")),
            State::File { x, .. } => {
                let mode = mode.unwrap_or(0o644);
                let mode = match x {
                    true => mode | 0o100 | ((mode & 0o044) >> 2),
                    false => mode & !0o111,
                };
                let flags = OFlags::WRONLY
                    | OFlags::CREATE
                    | OFlags::EXCL
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC;
                let file = openat(&folder.0, &name, flags, Mode::from_raw_mode(0o600))?;
                let mut file = File::from(file);
                let temp = temp(name);
                file.write_all(to.content)?;
                file.set_permissions(Permissions::from_mode(mode))?;
                rustix::fs::fsync(&file)?;
                Ok(temp)
            }
        }
    }

    fn take_free_place(self, name: &OsStr) -> Result<(), Why> {
        let renamed = self.folder.rename(&self.name, name, Way::Free);
        renamed.map_err(|e| match e.kind() {
            ErrorKind::AlreadyExists => Why::InTheWay,
            _ => Why::Failed(reason(&e)),
        })
    }

    fn change_places(self, name: &OsStr, from: &State) -> Result<(), Why> {
        let folder = self.folder;
        match folder.rename(&self.name, name, Way::Exchange) {
            Ok(()) => self.check(name, from, true),
            // This file system can't. Then there is a moment in which a change isn't noticed
            Err(e) if cannot(&e) => match folder.look(name).is_some_and(|now| now.state == *from) {
                true => renameat(&folder.0, &self.name, &folder.0, name)
                    .map_err(|e| Why::Failed(reason(&e.into()))),
                false => Err(Why::Changed),
            },
            Err(e) if e.kind() == ErrorKind::NotFound => Err(Why::Changed),
            Err(e) => Err(Why::Failed(reason(&e))),
        }
    }

    /// This is now what was at `name`. If it isn't what it should have been, it goes back there
    fn check(self, name: &OsStr, expected: &State, exchanged: bool) -> Result<(), Why> {
        let found = self.folder.look(&self.name);
        if found.is_some_and(|found| found.state == *expected) {
            return Ok(());
        }
        let way = if exchanged { Way::Exchange } else { Way::Free };
        if self.folder.rename(&self.name, name, way).is_err() {
            // Whatever it is, it isn't capy's. It keeps its odd name
            let kept = self.shown.join(&self.name).display().to_string();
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
