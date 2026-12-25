//! Opening files by the rules. A file is opened first, and then the path of what was opened is checked: a link that is
//! swapped in between (a background command could do that) leads nowhere. New files and folders are made step by step
//! below a folder that was checked, without following links.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use rustix::fs::{Mode, OFlags};

use super::Plan;

/// The path of an open file as it is now
pub fn path_of(file: impl AsFd) -> io::Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStringExt;
        let path = rustix::fs::getpath(file)?;
        Ok(PathBuf::from(std::ffi::OsString::from_vec(
            path.into_bytes(),
        )))
    }
    #[cfg(not(target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        fs::read_link(format!("/proc/self/fd/{}", file.as_fd().as_raw_fd()))
    }
}

impl Plan {
    fn allows(&self, file: impl AsFd, write: bool) -> anyhow::Result<()> {
        let path = path_of(file)?;
        self.decide(&path, write)
            .map_err(|why| self.closed(&path, write, why).into())
    }

    pub fn open_file(&self, path: &Path) -> anyhow::Result<File> {
        if !self.has_rules() {
            return Ok(File::open(path)?);
        }
        self.check(path, false)?;
        let file = File::open(path)?;
        self.allows(&file, false)?;
        Ok(file)
    }

    pub fn read_text(&self, path: &Path) -> anyhow::Result<String> {
        let mut text = String::new();
        self.open_file(path)?.read_to_string(&mut text)?;
        Ok(text)
    }

    /// Create or replace a file, with the folders it is in
    pub fn write_file(&self, path: &Path, content: &[u8]) -> anyhow::Result<()> {
        let folder = path.parent().filter(|dir| !dir.as_os_str().is_empty());
        let cannot_create = |dir: &Path| format!("cannot create directory {}", dir.display());
        let cannot_write = || format!("cannot write {}", path.display());
        if !self.has_rules() {
            if let Some(dir) = folder {
                fs::create_dir_all(dir).with_context(|| cannot_create(dir))?;
            }
            return fs::write(path, content).with_context(cannot_write);
        }
        self.check(path, true)?;
        // Without cutting it: it may turn out to be another file
        let mut file = match File::options().write(true).open(path) {
            Ok(file) => {
                self.allows(&file, true)?;
                if file.metadata()?.is_file() {
                    file.set_len(0)?;
                }
                file
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let folder = folder.unwrap_or(Path::new("."));
                let name = path.file_name().with_context(cannot_write)?;
                let folder = self.make_folder(folder, name)?;
                let flags = OFlags::WRONLY
                    | OFlags::CREATE
                    | OFlags::EXCL
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC;
                match rustix::fs::openat(&folder, name, flags, Mode::from_raw_mode(0o666)) {
                    Ok(file) => File::from(file),
                    Err(rustix::io::Errno::EXIST) => {
                        anyhow::bail!("cannot write {}: it is a link to nothing", path.display())
                    }
                    Err(e) => return Err(io::Error::from(e)).with_context(cannot_write),
                }
            }
            Err(e) => return Err(e).with_context(cannot_write),
        };
        file.write_all(content).with_context(cannot_write)
    }

    /// Open the folder for a new file, made with those above it if it isn't there. Only the file itself has to be open:
    /// the user may have opened just that
    fn make_folder(&self, dir: &Path, file: &OsStr) -> anyhow::Result<File> {
        let mut missing: Vec<&OsStr> = Vec::new();
        let mut there = dir;
        let mut folder = loop {
            let open = if there.as_os_str().is_empty() {
                Path::new(".")
            } else {
                there
            };
            match File::open(open) {
                Ok(folder) => break folder,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let name = there.file_name();
                    let (Some(name), Some(above)) = (name, there.parent()) else {
                        return Err(e)
                            .with_context(|| format!("cannot create directory {}", dir.display()));
                    };
                    missing.push(name);
                    there = above;
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("cannot open {}", there.display()));
                }
            }
        };
        let mut path = path_of(&folder)?;
        path.extend(missing.iter().rev());
        path.push(file);
        self.decide(&path, true)
            .map_err(|why| self.closed(&path, true, why))?;
        for name in missing.into_iter().rev() {
            let made = rustix::fs::mkdirat(&folder, name, Mode::from_raw_mode(0o777));
            // Somebody else may have made it just now
            if let Err(e) = made
                && e != rustix::io::Errno::EXIST
            {
                return Err(io::Error::from(e))
                    .with_context(|| format!("cannot create directory {}", dir.display()));
            }
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let next = rustix::fs::openat(&folder, name, flags, Mode::empty())
                .map_err(io::Error::from)
                .with_context(|| format!("cannot open {}", dir.display()))?;
            folder = File::from(next);
        }
        Ok(folder)
    }
}

/// A folder for commands' temporary files, made if it isn't there. False when something else has its name
pub fn own_folder(dir: &Path) -> bool {
    match crate::paths::create_private_dir_all(dir) {
        Ok(()) => crate::paths::check_strict_private_dir(dir).is_ok(),
        Err(_) => false,
    }
}
