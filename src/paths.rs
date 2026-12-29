//! The layout under `~/.capy` (design section 1.5) and the permission rules for it (section 9).
//!
//! `CAPY_HOME` replaces `~/.capy` as the root; tests point it at a temporary directory.
//! Directories capy creates here are `0700` and files `0600`: the threads directory holds conversations in plain text.
//!
//! Every file capy owns gets its path here, so one rule decides where they all live. Comments elsewhere that say
//! `~/.capy` mean this root. Other tools' folders (`~/.agents`, `~/.claude`) and `~/.local/bin` stay under `HOME`.

// The thread store is a library for the session to use; nothing outside the tests calls it yet
#![allow(dead_code)]

use std::ffi::OsString;
use std::fmt::Display;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The environment variable that replaces `~/.capy`
pub const CAPY_HOME_ENV: &str = "CAPY_HOME";

/// Longest socket path, without the trailing NUL: `sun_path` is 104 bytes on macOS and 108 on Linux
#[cfg(target_os = "macos")]
const MAX_SOCKET_PATH: usize = 103;
#[cfg(not(target_os = "macos"))]
const MAX_SOCKET_PATH: usize = 107;

/// The root of capy's files and the names of everything in it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    root: PathBuf,
    /// The one directory for the files of the one thread here: a sub-agent's, inside its thread's
    nested: Option<PathBuf>,
}

impl Home {
    /// The root to use: `CAPY_HOME` when set and not empty, otherwise `$HOME/.capy`. None without either.
    pub fn from_env() -> Option<Self> {
        Self::resolve(std::env::var_os(CAPY_HOME_ENV), std::env::var_os("HOME"))
    }

    /// `from_env` with the two values passed in, so tests never change the process environment.
    /// A relative `CAPY_HOME` is taken relative to the current directory, once, here.
    pub fn resolve(capy_home: Option<OsString>, home: Option<OsString>) -> Option<Self> {
        if let Some(root) = capy_home.filter(|value| !value.is_empty()) {
            let root = PathBuf::from(root);
            let root = std::path::absolute(&root).unwrap_or(root);
            return Some(Self::new(root));
        }
        let home = home.filter(|value| !value.is_empty())?;
        Some(Self::new(PathBuf::from(home).join(".capy")))
    }

    /// A root given directly (tests)
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            nested: None,
        }
    }

    /// The same home for a sub-agent of a thread: its journal, blobs and lock are all directly in `dir`, whatever its
    /// id, so nothing that looks at the threads finds them
    pub fn nested(&self, dir: PathBuf) -> Self {
        Self {
            root: self.root.clone(),
            nested: Some(dir),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    /// What the user wants from capy in every project (prompt.rs)
    pub fn instructions_file(&self) -> PathBuf {
        self.root.join("AGENTS.md")
    }

    pub fn history_file(&self) -> PathBuf {
        self.root.join("history.jsonl")
    }

    pub fn skills_dir(&self) -> PathBuf {
        self.root.join("skills")
    }

    pub fn threads_dir(&self) -> PathBuf {
        let nested = self.nested.clone();
        nested.unwrap_or_else(|| self.root.join("threads"))
    }

    pub fn thread_dir(&self, id: impl Display) -> PathBuf {
        match &self.nested {
            Some(dir) => dir.clone(),
            None => self.threads_dir().join(id.to_string()),
        }
    }

    pub fn journal_file(&self, id: impl Display) -> PathBuf {
        self.thread_dir(id).join("journal.jsonl")
    }

    pub fn meta_file(&self, id: impl Display) -> PathBuf {
        self.thread_dir(id).join("meta.json")
    }

    pub fn blobs_dir(&self, id: impl Display) -> PathBuf {
        self.thread_dir(id).join("blobs")
    }

    /// What the thread's background tasks print, `<number>.log`
    pub fn tasks_dir(&self, id: impl Display) -> PathBuf {
        self.thread_dir(id).join("tasks")
    }

    /// What `/undo` needs to bring files back
    pub fn undo_dir(&self, id: impl Display) -> PathBuf {
        self.thread_dir(id).join("undo")
    }

    /// The thread's sub-agents, each in a folder with its number
    pub fn agents_dir(&self, id: impl Display) -> PathBuf {
        self.thread_dir(id).join("agents")
    }

    pub fn run_dir(&self) -> PathBuf {
        let nested = self.nested.clone();
        nested.unwrap_or_else(|| self.root.join("run"))
    }

    /// What clients show to a thread's process where commands can reach its socket (daemon/token.rs)
    pub fn token_file(&self) -> PathBuf {
        self.root.join("run").join("token")
    }

    /// Held with an exclusive lock by the thread's live owner (section 1.3)
    pub fn lock_file(&self, id: impl Display) -> PathBuf {
        self.run_dir().join(format!("{id}.lock"))
    }

    /// The socket's preferred place. Use `socket_path` to get the one that fits the platform limit.
    pub fn socket_file(&self, id: impl Display) -> PathBuf {
        self.run_dir().join(format!("{id}.sock"))
    }

    /// pid, version, protocol range and state of the live daemon, for listings
    pub fn run_info_file(&self, id: impl Display) -> PathBuf {
        self.run_dir().join(format!("{id}.json"))
    }

    /// UI state handed to a restarting client (section 6)
    pub fn ui_state_file(&self, pid: u32) -> PathBuf {
        self.run_dir().join(format!("ui-{pid}.json"))
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn daemon_log(&self) -> PathBuf {
        self.logs_dir().join("daemon.log")
    }

    pub fn versions_dir(&self) -> PathBuf {
        self.root.join("versions")
    }

    pub fn version_dir(&self, version: &str) -> PathBuf {
        self.versions_dir().join(version)
    }

    /// Symlink to the installed version's directory, flipped by the updater
    pub fn current_link(&self) -> PathBuf {
        self.root.join("current")
    }

    pub fn update_state(&self) -> PathBuf {
        self.root.join("update.json")
    }

    pub fn update_lock(&self) -> PathBuf {
        self.root.join("update.lock")
    }

    /// Create the root (`0700`) when it is missing, then check it belongs to this user and nobody else can write to
    /// it. An existing root is not tightened: older capy versions created it with the default mode, and what it
    /// holds directly (config, input history) is no secret. The directories under it that are, are `0700`.
    pub fn ensure_root(&self) -> io::Result<()> {
        if !self.root.exists() {
            create_private_dir_all(&self.root)?;
        }
        check_not_shared(&self.root)
    }

    /// Create `dir` (a directory under the root) and the root itself when missing, and make sure `dir` is `0700`
    /// and ours. An existing directory with a wider mode is tightened.
    pub fn ensure_private_dir(&self, dir: &Path) -> io::Result<()> {
        self.ensure_root()?;
        if !dir.exists() {
            create_private_dir_all(dir)?;
        }
        tighten_dir(dir)
    }

    /// Where the thread's socket goes: `run/<id>.sock` when that path fits the platform limit, otherwise
    /// `$XDG_RUNTIME_DIR/capy/` or `/tmp/capy-<uid>/`. A fallback directory must be a real directory of this user with
    /// mode `0700` (created that way when missing); anything else is refused.
    pub fn socket_path(&self, id: impl Display) -> io::Result<PathBuf> {
        let preferred = self.socket_file(&id);
        if preferred.as_os_str().len() <= MAX_SOCKET_PATH {
            return Ok(preferred);
        }
        let dir = fallback_socket_dir(std::env::var_os("XDG_RUNTIME_DIR"))?;
        let path = dir.join(format!("{id}.sock"));
        if path.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(io::Error::other(format!(
                "no socket path short enough for thread {id}"
            )));
        }
        Ok(path)
    }
}

/// Where [`fallback_socket_dir`] may be, for this process and for others with another environment
pub fn fallback_socket_dirs() -> Vec<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty());
    let temp = std::env::temp_dir();
    [
        runtime.map(|runtime| PathBuf::from(runtime).join("capy")),
        Some(temp.join(format!("capy-{}", effective_uid()))),
        Some(Path::new("/tmp").join(format!("capy-{}", effective_uid()))),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The directory for sockets whose path under the root would be too long. Created `0700` when missing.
pub fn fallback_socket_dir(xdg_runtime_dir: Option<OsString>) -> io::Result<PathBuf> {
    let dir = match xdg_runtime_dir.filter(|value| !value.is_empty()) {
        Some(runtime) => PathBuf::from(runtime).join("capy"),
        None => std::env::temp_dir().join(format!("capy-{}", effective_uid())),
    };
    match fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // Not recursive: the parent (/tmp, the runtime dir) must already exist
            let mut builder = fs::DirBuilder::new();
            set_dir_mode(&mut builder);
            match builder.create(&dir) {
                Ok(()) => {}
                // Someone else made it first; it is checked below like any existing directory
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    }
    check_strict_private_dir(&dir)?;
    Ok(dir)
}

/// `create_dir_all` with mode `0700` for every directory it creates
pub fn create_private_dir_all(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    set_dir_mode(&mut builder);
    builder.create(dir)
}

/// Open `path` for appending, creating it with mode `0600`. Each `write_all` of one line on it is one append,
/// so several writers do not interleave within a line.
pub fn open_append_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    set_file_mode(&mut options);
    options.open(path)
}

/// `open_append_private` for a file that must not exist yet
pub fn create_new_append_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.append(true).create_new(true);
    set_file_mode(&mut options);
    options.open(path)
}

/// Create a new file with mode `0600`. Fails if it exists.
pub fn create_new_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    set_file_mode(&mut options);
    options.open(path)
}

/// Write `bytes` to `path` so that readers see the old file or the new one, never a part: a `0600` temporary file
/// next to it, `sync_data`, then a rename over it.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace(path, bytes, true)
}

/// `write_private_atomic` without the sync, for files that mean nothing after a power cut (`run/<id>.json`)
pub fn replace_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    replace(path, bytes, false)
}

fn replace(path: &Path, bytes: &[u8], sync: bool) -> io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other(format!("{} has no file name", path.display())))?;
    let mut tmp_name = OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = path.with_file_name(tmp_name);
    let result = (|| {
        let mut file = create_new_private(&tmp)?;
        file.write_all(bytes)?;
        if sync {
            file.sync_data()?;
        }
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// The effective user id of this process
#[cfg(unix)]
pub fn effective_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[cfg(not(unix))]
pub fn effective_uid() -> u32 {
    0
}

#[cfg(unix)]
fn set_dir_mode(builder: &mut fs::DirBuilder) {
    use std::os::unix::fs::DirBuilderExt;
    builder.mode(0o700);
}

#[cfg(not(unix))]
fn set_dir_mode(_: &mut fs::DirBuilder) {}

#[cfg(unix)]
fn set_file_mode(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600);
}

#[cfg(not(unix))]
fn set_file_mode(_: &mut OpenOptions) {}

/// The root must be a directory of this user that neither the group nor others can write to (section 9)
#[cfg(unix)]
pub fn check_not_shared(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(refused(dir, "is not a directory"));
    }
    if meta.uid() != effective_uid() {
        return Err(refused(dir, "belongs to another user"));
    }
    if meta.mode() & 0o022 != 0 {
        return Err(refused(dir, "can be written by other users"));
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn check_not_shared(_: &Path) -> io::Result<()> {
    Ok(())
}

/// A directory capy manages must be ours; a wider mode than `0700` is tightened
#[cfg(unix)]
fn tighten_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(refused(dir, "is not a directory"));
    }
    if meta.uid() != effective_uid() {
        return Err(refused(dir, "belongs to another user"));
    }
    if meta.mode() & 0o777 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

/// A shared place like `/tmp`: a real directory (not a symlink) of this user with mode exactly `0700`
#[cfg(unix)]
pub fn check_strict_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(refused(dir, "is not a real directory"));
    }
    if meta.uid() != effective_uid() {
        return Err(refused(dir, "belongs to another user"));
    }
    if meta.mode() & 0o777 != 0o700 {
        return Err(refused(dir, "does not have mode 0700"));
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn check_strict_private_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

fn refused(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("refusing to use {}: it {why}", path.display()),
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The mode bits of a file or directory
    #[cfg(unix)]
    pub(crate) fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn capy_home_wins_over_home() {
        let home = Home::resolve(Some("/x/capy".into()), Some("/home/me".into())).unwrap();
        assert_eq!(home.root(), Path::new("/x/capy"));
        let home = Home::resolve(Some("".into()), Some("/home/me".into())).unwrap();
        assert_eq!(home.root(), Path::new("/home/me/.capy"));
        let home = Home::resolve(None, Some("/home/me".into())).unwrap();
        assert_eq!(home.root(), Path::new("/home/me/.capy"));
        assert!(Home::resolve(None, Some("".into())).is_none());
        assert!(Home::resolve(None, None).is_none());
        // Relative: made absolute once
        let home = Home::resolve(Some("rel/capy".into()), None).unwrap();
        assert!(home.root().is_absolute());
        assert!(home.root().ends_with("rel/capy"));
    }

    #[test]
    fn layout_names() {
        let home = Home::new("/c");
        assert_eq!(home.config_file(), Path::new("/c/config.toml"));
        assert_eq!(home.history_file(), Path::new("/c/history.jsonl"));
        assert_eq!(home.skills_dir(), Path::new("/c/skills"));
        assert_eq!(
            home.journal_file("t1"),
            Path::new("/c/threads/t1/journal.jsonl")
        );
        assert_eq!(home.meta_file("t1"), Path::new("/c/threads/t1/meta.json"));
        assert_eq!(home.blobs_dir("t1"), Path::new("/c/threads/t1/blobs"));
        assert_eq!(home.lock_file("t1"), Path::new("/c/run/t1.lock"));
        assert_eq!(home.socket_file("t1"), Path::new("/c/run/t1.sock"));
        assert_eq!(home.run_info_file("t1"), Path::new("/c/run/t1.json"));
        assert_eq!(home.ui_state_file(42), Path::new("/c/run/ui-42.json"));
        assert_eq!(home.daemon_log(), Path::new("/c/logs/daemon.log"));
        assert_eq!(home.version_dir("0.4.0"), Path::new("/c/versions/0.4.0"));
        assert_eq!(home.current_link(), Path::new("/c/current"));
        assert_eq!(home.update_state(), Path::new("/c/update.json"));
        assert_eq!(home.update_lock(), Path::new("/c/update.lock"));
    }

    #[test]
    fn short_socket_paths_stay_under_run() {
        let home = Home::new("/c");
        assert_eq!(home.socket_path("t1").unwrap(), Path::new("/c/run/t1.sock"));
    }

    #[cfg(unix)]
    #[test]
    fn long_socket_paths_move_to_a_private_runtime_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let deep = tmp.path().join("d".repeat(120));
        let dir = fallback_socket_dir(Some(tmp.path().as_os_str().to_owned())).unwrap();
        assert_eq!(dir, tmp.path().join("capy"));
        assert_eq!(mode(&dir), 0o700);
        // Idempotent
        assert_eq!(
            fallback_socket_dir(Some(tmp.path().as_os_str().to_owned())).unwrap(),
            dir
        );
        let home = Home::new(&deep);
        assert!(home.socket_file("t1").as_os_str().len() > MAX_SOCKET_PATH);
        let path = home.socket_path("t1").unwrap();
        assert!(path.as_os_str().len() <= MAX_SOCKET_PATH);
        assert_eq!(path.file_name().unwrap(), "t1.sock");
    }

    #[cfg(unix)]
    #[test]
    fn fallback_socket_dir_refuses_a_loose_mode_or_a_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path().join("rt");
        fs::create_dir(&runtime).unwrap();
        let dir = runtime.join("capy");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let err = fallback_socket_dir(Some(runtime.clone().into())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let runtime2 = tmp.path().join("rt2");
        fs::create_dir(&runtime2).unwrap();
        std::os::unix::fs::symlink(&dir, runtime2.join("capy")).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let err = fallback_socket_dir(Some(runtime2.into())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn private_dirs_and_files_have_owner_only_modes() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = Home::new(tmp.path().join("capy"));
        home.ensure_private_dir(&home.threads_dir()).unwrap();
        assert_eq!(mode(home.root()), 0o700);
        assert_eq!(mode(&home.threads_dir()), 0o700);

        // An existing subdirectory with a wide mode is tightened
        fs::create_dir(home.run_dir()).unwrap();
        fs::set_permissions(home.run_dir(), fs::Permissions::from_mode(0o755)).unwrap();
        home.ensure_private_dir(&home.run_dir()).unwrap();
        assert_eq!(mode(&home.run_dir()), 0o700);

        let file = home.root().join("f");
        write_private_atomic(&file, b"one").unwrap();
        assert_eq!(mode(&file), 0o600);
        write_private_atomic(&file, b"two").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"two");
        // No temporary file left over
        let names: Vec<_> = fs::read_dir(home.root())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            names
                .iter()
                .all(|name| !name.to_string_lossy().contains(".tmp-"))
        );

        let log = home.root().join("log");
        let mut f = open_append_private(&log).unwrap();
        f.write_all(b"a\n").unwrap();
        assert_eq!(mode(&log), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_root_others_can_write_to_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("capy");
        fs::create_dir(&root).unwrap();
        // An older capy's default mode is accepted as it is
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        let home = Home::new(&root);
        home.ensure_root().unwrap();
        assert_eq!(mode(&root), 0o755);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
        let err = home.ensure_root().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("written by other users"));
        let err = home.ensure_private_dir(&home.threads_dir()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn a_sub_agents_files_are_all_in_its_threads_folder() {
        let home = Home::new("/h");
        let dir = home.agents_dir("t").join("3");
        assert_eq!(dir, Path::new("/h/threads/t/agents/3"));
        let nested = home.nested(dir.clone());
        assert_eq!(nested.journal_file("x"), dir.join("journal.jsonl"));
        assert_eq!(nested.lock_file("x"), dir.join("x.lock"));
        assert_eq!(nested.config_file(), home.config_file());
    }
}
