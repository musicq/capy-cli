//! The sandbox of Linux (docs/design/sandbox.md, section 9). There are two ways, tried once at the start:
//!
//! - Landlock: the kernel lets a process give up what it can reach. It only knows what is open, for a folder and all that
//!   is in it. A folder with something closed inside is opened by what is in it, one by one ([`Tree::cover`]).
//! - bubblewrap: a program that gives a command a view of the files in which closed ones are missing.
//!
//! Both are made from the same rules as everything else (rules.rs).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, PipeReader, PipeWriter};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use nix::libc;

use super::files::path_of;
use super::rules::{Rule, decide};

/// How commands are held here
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    /// With this version of its interface
    Landlock(i32),
    Bubblewrap,
}

/// The first version that asks before a command connects to a socket: Linux 7.1
const SOCKETS: i32 = 9;
/// The first that asks before a file is cut off: Linux 6.2. Without that a command could empty every file of the user
const LEAST: i32 = 3;

impl Way {
    /// Sockets are open or closed like files. If not, commands reach every program that listens on one
    pub fn covers_sockets(self) -> bool {
        match self {
            Self::Landlock(version) => version >= SOCKETS,
            Self::Bubblewrap => true,
        }
    }
}

/// Why there is no sandbox, and what helps
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Missing {
    pub reason: &'static str,
    pub help: &'static str,
}

const NEITHER: Missing = Missing {
    reason: "this system has neither Landlock (Linux 6.2 or later) nor bubblewrap",
    help: "Installing bubblewrap fixes it",
};
const NOT_ALLOWED: Missing = Missing {
    reason: "this system has no Landlock (Linux 6.2 or later) and doesn't let bubblewrap start",
    help: "It needs user namespaces, which this system or container restricts",
};

/// For tests of the real binary, only with a scripted model: `landlock`, `old-landlock`, `bubblewrap` or `none`
const TEST_WAY: &str = "CAPY_TEST_SANDBOX";

/// The first way that works here
pub fn find() -> Result<Way, Missing> {
    static FOUND: OnceLock<Result<Way, Missing>> = OnceLock::new();
    *FOUND.get_or_init(|| {
        let found = wanted(ways());
        match found {
            Ok(way) => tracing::info!("sandbox: {way:?}"),
            Err(missing) => tracing::warn!("no sandbox: {}", missing.reason),
        }
        found
    })
}

/// The same for `capy doctor`: no trial takes longer than `limit`, and `said` gets what is wrong with those that failed
pub fn find_within(limit: Duration, said: &mut Vec<String>) -> Result<Way, Missing> {
    wanted(ways_by(|way, command| {
        let done = super::check::run_within(command, limit);
        if let Err(problem) = &done {
            said.push(format!("{} {problem}", way.name()));
        }
        done.is_ok()
    }))
}

/// The best of these, or the one that a test asks for
fn wanted(ways: Vec<Way>) -> Result<Way, Missing> {
    let wanted = std::env::var(TEST_WAY).ok();
    let wanted = wanted.filter(|_| std::env::var_os(crate::llm::scripted::ENV).is_some());
    match wanted.as_deref() {
        None | Some("") => choose(&ways),
        Some("none") => Err(NEITHER),
        Some(name) => {
            let found = ways.into_iter().find(|way| name == way.name());
            found.ok_or(NEITHER)
        }
    }
}

fn choose(ways: &[Way]) -> Result<Way, Missing> {
    let best = ways.iter().find(|way| way.covers_sockets());
    let missing = match bubblewrap() {
        Some(_) => NOT_ALLOWED,
        None => NEITHER,
    };
    best.or(ways.first()).copied().ok_or(missing)
}

impl Way {
    pub fn name(self) -> &'static str {
        match self {
            Self::Landlock(version) if version >= SOCKETS => "landlock",
            Self::Landlock(_) => "old-landlock",
            Self::Bubblewrap => "bubblewrap",
        }
    }
}

/// Everything that works here, the best first
pub fn ways() -> Vec<Way> {
    ways_by(
        |way, mut command| match crate::start::output(&mut command) {
            Ok(output) if output.status.success() => true,
            Ok(output) => {
                let error = String::from_utf8_lossy(&output.stderr);
                tracing::info!("no {}: {}", way.name(), error.trim());
                false
            }
            Err(e) => {
                tracing::info!("no {}: {e}", way.name());
                false
            }
        },
    )
}

/// The same, with a word about each that doesn't work
#[cfg(test)]
pub fn ways_or_say_so() -> Vec<Way> {
    let ways = ways();
    for name in ["landlock", "old-landlock", "bubblewrap"] {
        if !ways.iter().any(|way| way.name() == name) {
            crate::not_tested::no_sandbox(name);
        }
    }
    ways
}

/// The ways whose trial, a command that does nothing, `runs`. An older Landlock is a newer one that isn't asked for all
/// it can do
fn ways_by(mut runs: impl FnMut(Way, Command) -> bool) -> Vec<Way> {
    let mut ways = Vec::new();
    let version = landlock_version();
    let mut works = |way: Way| {
        let nothing = Reach {
            rules: &[],
            sockets: &[],
            no_sockets: &[],
            own_agent: None,
            pinned: &[],
            temps: &[],
            closed_file: None,
            no_network: false,
        };
        let mut command = way.command(&nothing, "/bin/sh".as_ref());
        command.args(["-c", ":"]).stdin(Stdio::null());
        runs(way, command)
    };
    if version >= SOCKETS && works(Way::Landlock(version)) {
        ways.push(Way::Landlock(version));
    }
    if bubblewrap().is_some() && works(Way::Bubblewrap) {
        ways.push(Way::Bubblewrap);
    }
    let old = Way::Landlock(version.min(SOCKETS - 1));
    if version >= LEAST && works(old) {
        ways.push(old);
    }
    ways
}

/// Only where a command can't have put it
fn bubblewrap() -> Option<PathBuf> {
    let dirs = [
        "/usr/bin",
        "/bin",
        "/usr/local/bin",
        "/run/current-system/sw/bin",
    ];
    let mut found = dirs.iter().map(|dir| Path::new(dir).join("bwrap"));
    found.find(|path| path.is_file())
}

/// What a command is to reach
pub struct Reach<'a> {
    pub rules: &'a [Rule],
    /// Sockets, and folders with sockets, that are open
    pub sockets: &'a [PathBuf],
    /// Folders where they are closed all the same
    pub no_sockets: &'a [PathBuf],
    /// But for this one
    pub own_agent: Option<&'a Path>,
    /// Folders that must stay where they are
    pub pinned: &'a [PathBuf],
    pub temps: &'a [PathBuf],
    /// A file that nobody can read, to put over closed ones
    pub closed_file: Option<&'a Path>,
    /// For what capy runs itself. Landlock knows only TCP, and that from Linux 6.7 on
    pub no_network: bool,
}

impl Way {
    /// `program`, held to that. It leads a session of its own: without the user's terminal, nothing can be typed into it
    pub fn command(self, reach: &Reach, program: &std::ffi::OsStr) -> Command {
        let (mut command, ruleset) = match self {
            Self::Landlock(version) => (Command::new(program), landlock(version, reach)),
            Self::Bubblewrap => {
                let bwrap = bubblewrap().unwrap_or_else(|| "bwrap".into());
                let mut command = Command::new(bwrap);
                command.args(view(reach)).arg("--").arg(program);
                // What bubblewrap leaves out: sockets that have a name but no file, such as X11's
                let scopes = Ruleset {
                    scoped: scopes(landlock_version()),
                    ..Ruleset::default()
                };
                let scopes = (scopes.scoped != 0).then(|| create(&scopes));
                (command, scopes.transpose())
            }
        };
        // SAFETY: only system calls between fork and exec, with what was made before the fork
        unsafe {
            command.pre_exec(move || {
                rustix::process::setsid()?;
                match &ruleset {
                    Ok(None) => Ok(()),
                    Ok(Some(ruleset)) => restrict(ruleset),
                    // Better no command than one that isn't held
                    Err(e) => Err(io::Error::from_raw_os_error(
                        e.raw_os_error().unwrap_or(libc::EPERM),
                    )),
                }
            });
        }
        command
    }
}

// ---------------------------------------------------------------------------------------------------------------
// What is open, folder by folder

/// What a path is open for
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Open {
    read: bool,
    write: bool,
}

/// The paths with rules, and how each is open. What is between two of them is as the upper one
struct Tree(BTreeMap<PathBuf, Open>);

impl Tree {
    fn new(rules: &[Rule]) -> Self {
        let open = |path: &Path| Open {
            read: decide(rules, path, false).is_ok(),
            write: decide(rules, path, true).is_ok(),
        };
        let mut paths: BTreeMap<PathBuf, Open> = rules
            .iter()
            .map(|rule| (rule.path.clone(), open(&rule.path)))
            .collect();
        paths.insert("/".into(), open(Path::new("/")));
        Self(paths)
    }

    /// How this path is open
    fn at(&self, path: &Path) -> Open {
        let mut above = path.ancestors().filter_map(|path| self.0.get(path));
        // There is always one for the root
        let closed = Open {
            read: false,
            write: false,
        };
        above.next().copied().unwrap_or(closed)
    }

    /// The paths with rules below this one. They follow it: paths are ordered part by part
    fn below<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = (&'a Path, Open)> {
        let from = (
            std::ops::Bound::Excluded(path.to_path_buf()),
            std::ops::Bound::Unbounded,
        );
        self.0
            .range(from)
            .take_while(move |(below, _)| below.starts_with(path))
            .map(|(path, open)| (path.as_path(), *open))
    }

    /// The fewest paths that are open for this, with all that is in them
    fn open(&self, is: fn(Open) -> bool) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let root = Path::new("/");
        match self.0.get(root).is_some_and(|open| is(*open)) {
            true => self.cover(root, is, &mut found),
            false => self.look_below(root, is, &mut found),
        }
        found
    }

    /// `path` is open
    fn cover(&self, path: &Path, is: fn(Open) -> bool, found: &mut Vec<PathBuf>) {
        // Something that isn't there has nothing to hide, unless it only must not be made
        let is_closed = |(below, open): (&Path, Open)| !is(open) && (open.read || below.exists());
        if !self.below(path).any(is_closed) {
            return found.push(path.to_path_buf());
        }
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            let child = entry.path();
            match self.0.get(&child) {
                Some(open) if !is(*open) => self.look_below(&child, is, found),
                // What it leads to counts, not the link
                _ if entry.file_type().is_ok_and(|kind| kind.is_symlink()) => {}
                _ => self.cover(&child, is, found),
            }
        }
    }

    /// `path` is closed: only what has a rule of its own can be open
    fn look_below(&self, path: &Path, is: fn(Open) -> bool, found: &mut Vec<PathBuf>) {
        let mut done: Option<&Path> = None;
        for (below, open) in self.below(path) {
            if is(open) && !done.is_some_and(|done| below.starts_with(done)) {
                self.cover(below, is, found);
                done = Some(below);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Landlock. Its numbers are the same on every processor

const CREATE_RULESET: libc::c_long = 444;
const ADD_RULE: libc::c_long = 445;
const RESTRICT_SELF: libc::c_long = 446;

const EXECUTE: u64 = 1;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
/// Making and removing whatever can be in a folder
const CHANGE_DIR: u64 = 0b1_1111_1111 << 4;
/// Serving and connecting
const TCP: u64 = 0b11;
/// Moving and linking to another folder
const REFER: u64 = 1 << 13;
const TRUNCATE: u64 = 1 << 14;
const IOCTL_DEV: u64 = 1 << 15;
const RESOLVE_UNIX: u64 = 1 << 16;

const READ: u64 = EXECUTE | READ_FILE | READ_DIR;
const WRITE: u64 = WRITE_FILE | CHANGE_DIR | REFER | TRUNCATE;
/// What can be allowed for something that isn't a folder
const FILE: u64 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE | IOCTL_DEV | RESOLVE_UNIX;

#[repr(C)]
#[derive(Default)]
struct Ruleset {
    files: u64,
    net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneath {
    allowed: u64,
    parent: i32,
}

fn landlock_version() -> i32 {
    static VERSION: OnceLock<i32> = OnceLock::new();
    *VERSION.get_or_init(|| {
        // SAFETY: with this flag it only returns a number
        let version =
            unsafe { libc::syscall(CREATE_RULESET, std::ptr::null::<Ruleset>(), 0usize, 1u32) };
        i32::try_from(version).unwrap_or(-1)
    })
}

/// Signals, and sockets with a name that is no path, only to what the command started itself: Linux 6.12
fn scopes(version: i32) -> u64 {
    if version >= 6 { 0b11 } else { 0 }
}

#[cfg(test)]
pub fn closes_nameless_sockets(way: Way) -> bool {
    let version = match way {
        Way::Landlock(version) => version,
        Way::Bubblewrap => landlock_version(),
    };
    scopes(version) != 0
}

/// Also when this system's Landlock is asked for less than it can do: bubblewrap always does
#[cfg(test)]
pub fn closes_tcp() -> bool {
    landlock_version() >= 4 || landlock_version() < LEAST
}

fn create(ruleset: &Ruleset) -> io::Result<OwnedFd> {
    // Older kernels know a shorter one, and take a longer one if the rest is 0
    let size = std::mem::size_of::<Ruleset>();
    // SAFETY: a pointer to a struct of this size; the file descriptor that comes back is nobody else's
    unsafe {
        let fd = libc::syscall(CREATE_RULESET, std::ptr::from_ref(ruleset), size, 0u32);
        match libc::c_int::try_from(fd) {
            Ok(fd) if fd >= 0 => Ok(OwnedFd::from_raw_fd(fd)),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// Allow this for a path and all that is in it. Nothing for one that isn't there or that leads elsewhere
fn allow(ruleset: &OwnedFd, path: &Path, mut allowed: u64) -> io::Result<()> {
    let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // The standard library wants an access mode, which O_PATH ignores
    let opened = File::options().read(true).custom_flags(flags).open(path);
    let Ok(file) = opened else { return Ok(()) };
    // A command may have put a link on the way just now, or removed it. (File systems over a network don't even know a
    // removed file that is open)
    let (Ok(real), Ok(meta)) = (path_of(&file), file.metadata()) else {
        return Ok(());
    };
    if real != path {
        return Ok(());
    }
    if !meta.is_dir() {
        allowed &= FILE;
    }
    if allowed == 0 {
        return Ok(());
    }
    let rule = PathBeneath {
        allowed,
        parent: file.as_raw_fd(),
    };
    // SAFETY: the struct for this kind of rule (1), which the kernel copies
    let result = unsafe {
        let rule = std::ptr::from_ref(&rule);
        libc::syscall(ADD_RULE, ruleset.as_raw_fd(), 1u32, rule, 0u32)
    };
    match result {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// In the new process
fn restrict(ruleset: &OwnedFd) -> io::Result<()> {
    // SAFETY: two calls with numbers only
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
            || libc::syscall(RESTRICT_SELF, ruleset.as_raw_fd(), 0u32) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Devices that commands may use. Not disks, and not the terminal of capy
const DEVICES: &[&str] = &[
    "null", "zero", "full", "random", "urandom", "ptmx", "pts", "shm",
];

/// Graphics cards
fn cards() -> Vec<PathBuf> {
    let entries = fs::read_dir("/dev").into_iter().flatten().flatten();
    let is_card = |path: &PathBuf| {
        let name = path.file_name().and_then(|name| name.to_str());
        name.is_some_and(|name| matches!(name, "dri" | "kfd") || name.starts_with("nvidia"))
    };
    entries.map(|entry| entry.path()).filter(is_card).collect()
}

/// Services that programs ask for names of computers and people, and the system's log
const SERVICES: &[&str] = &[
    "/run/nscd",
    "/run/systemd/resolve",
    "/run/systemd/journal",
    "/run/avahi-daemon",
];

fn landlock(version: i32, reach: &Reach) -> io::Result<Option<OwnedFd>> {
    let mut handled = READ | WRITE;
    if version >= 5 {
        handled |= IOCTL_DEV;
    }
    if version >= SOCKETS {
        handled |= RESOLVE_UNIX;
    }
    let ruleset = create(&Ruleset {
        files: handled,
        net: if reach.no_network && version >= 4 {
            TCP
        } else {
            0
        },
        scoped: scopes(version),
    })?;

    let mut rules = reach.rules.to_vec();
    // The terminals and disks in it. The rest of it is opened below
    rules.push(Rule::closed("/dev", super::Why::Outside));
    // Folders of capy that hold only sockets, in a temporary folder: closing one would mean that nothing new can be
    // made beside it. The sockets themselves are closed below, or ask for a token
    let in_temps = |path: &Path| reach.temps.iter().any(|dir| path.starts_with(dir));
    let only_sockets = reach.no_sockets.get(1..).unwrap_or_default();
    rules.retain(|rule| !(only_sockets.contains(&rule.path) && in_temps(&rule.path)));
    let tree = Tree::new(&rules);

    let mut allowed: BTreeMap<PathBuf, u64> = BTreeMap::new();
    let mut add = |path: PathBuf, rights: u64| *allowed.entry(path).or_default() |= rights;
    for path in tree.open(|open| open.read) {
        add(path, READ);
    }
    for path in tree.open(|open| open.write) {
        add(path, WRITE);
    }
    let devices = DEVICES.iter().map(|name| Path::new("/dev").join(name));
    for path in devices.chain(cards()) {
        add(path, READ | WRITE_FILE | TRUNCATE | CHANGE_DIR | IOCTL_DEV);
    }
    if version >= SOCKETS {
        let services = SERVICES.iter().map(Path::new);
        let sockets = reach.sockets.iter().map(PathBuf::as_path);
        for path in sockets.chain(services) {
            for path in without(path, reach.no_sockets) {
                add(path, RESOLVE_UNIX);
            }
        }
        if let Some(agent) = reach.own_agent {
            add(agent.to_path_buf(), RESOLVE_UNIX);
        }
    }
    for (path, rights) in allowed {
        allow(&ruleset, &path, rights & handled)?;
    }
    Ok(Some(ruleset))
}

/// `path`, or what is in it when some of that is closed
fn without(path: &Path, closed: &[PathBuf]) -> Vec<PathBuf> {
    if closed.iter().any(|closed| path.starts_with(closed)) {
        return Vec::new();
    }
    let holds = |closed: &&PathBuf| closed.starts_with(path) && closed.exists();
    if closed.iter().find(holds).is_none() {
        return vec![path.to_path_buf()];
    }
    let entries = fs::read_dir(path).into_iter().flatten().flatten();
    entries
        .flat_map(|entry| without(&entry.path(), closed))
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------
// bubblewrap

/// What of `/run` commands need. The rest are sockets of the system, one of which starts programs outside
const RUN: &[&str] = &[
    "/run/systemd/resolve",
    "/run/systemd/journal",
    "/run/systemd/system",
    "/run/resolvconf",
    "/run/NetworkManager/resolv.conf",
    "/run/NetworkManager/no-stub-resolv.conf",
    "/run/connman",
    "/run/nscd",
    "/run/avahi-daemon",
    "/run/current-system",
    "/run/booted-system",
    "/run/opengl-driver",
    "/run/opengl-driver-32",
    "/run/utmp",
];

/// The arguments of bubblewrap up to the program
fn view(reach: &Reach) -> Vec<OsString> {
    let mut args = Args(Vec::new(), BTreeSet::new());
    let root = Path::new("/");
    args.path("--ro-bind", root, root);
    args.0
        .extend(["--dev", "/dev", "--proc", "/proc"].map(Into::into));
    if reach.no_network {
        args.0.push("--unshare-net".into());
    }
    // bubblewrap makes the other devices itself
    for path in cards() {
        args.path("--dev-bind-try", &path, &path);
    }
    args.0
        .extend(["--unshare-pid", "--unshare-ipc", "--tmpfs", "/run"].map(Into::into));
    let is_real = |path: &Path| path.canonicalize().is_ok_and(|real| real == path);
    for path in RUN.iter().map(Path::new) {
        if path.exists() {
            args.path("--ro-bind-try", path, path);
        }
    }

    // From the outside in: what is mounted later covers what was there
    let mut tree = Tree::new(reach.rules);
    for path in reach.pinned {
        let open = tree.at(path);
        tree.0.entry(path.clone()).or_insert(open);
    }
    let mut seen: Vec<(&Path, Open)> = Vec::new();
    let mut closed: Vec<&Path> = Vec::new();
    let mut shown: Vec<&Path> = Vec::new();
    for (path, open) in tree.0.iter().map(|(path, open)| (path.as_path(), *open)) {
        while seen
            .last()
            .is_some_and(|(above, _)| !path.starts_with(above))
        {
            seen.pop();
        }
        let above = seen.last().copied();
        let around = above.map(|(_, open)| open);
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        // One that is mounted can't be moved either
        let is_pinned = reach.pinned.iter().any(|pinned| pinned == path);
        if around == Some(open) && !is_pinned {
            continue;
        }
        if meta.is_symlink() {
            // Its folder is covered: the link itself is missing then
            if let Ok(target) = fs::read_link(path)
                && open.read
                && let Some((above, Open { read: false, .. })) = above
            {
                args.folders(above, path);
                args.path("--symlink", &target, path);
            }
            continue;
        }
        if path == root {
            seen.push((path, open));
            continue;
        }
        if !is_real(path) {
            continue;
        }
        if let Some((above, Open { read: false, .. })) = above {
            args.folders(above, path);
        }
        match open {
            Open {
                read: true,
                write: true,
            } => args.path("--bind-try", path, path),
            Open { read: true, .. } => args.path("--ro-bind-try", path, path),
            // Listing it is an error then, not an empty folder
            _ if meta.is_dir() => {
                args.0
                    .extend(["--perms", "0111", "--tmpfs"].map(Into::into));
                args.0.push(path.into());
                closed.push(path);
            }
            _ => cover(&mut args, reach, path),
        }
        if open.read {
            shown.push(path);
        }
        seen.push((path, open));
    }
    let sockets = reach.sockets.iter().map(PathBuf::as_path);
    let sockets: Vec<&Path> = sockets
        .filter(|path| !reach.no_sockets.iter().any(|dir| path.starts_with(dir)))
        .collect();
    for path in &sockets {
        // Those in an open folder are there already. Once more, and it would cover what covers closed files in it
        let in_run = path.starts_with("/run") && !shown.iter().any(|dir| path.starts_with(dir));
        let hidden = in_run || !tree.at(path).read;
        if hidden && is_real(path) {
            args.path("--bind-try", path, path);
        }
    }
    let is_open = |path: &Path| sockets.iter().any(|open| path.starts_with(open));
    for temp in reach.temps {
        for socket in sockets_in(temp, 2) {
            if !is_open(&socket) && tree.at(&socket).read {
                cover(&mut args, reach, &socket);
            }
        }
    }
    // Last, so that what is in them could be mounted. A program that writes there hears that it can't
    for path in closed {
        args.0.push("--remount-ro".into());
        args.0.push(path.into());
    }
    args.0
}

/// Let bash in bubblewrap, `bash` so far without arguments, print into `output`. What bubblewrap itself says comes from
/// the pipe that is returned.
///
/// bubblewrap's first process in the sandbox stays for as long as anything runs there, and it keeps what it was given as
/// stdout and stderr. With the command's pipe there, a command would last until all that it left running has ended. It
/// closes everything else, so the pipe comes under another number, and a first bash makes it stdout and stderr for the
/// real one, whose arguments the caller adds
pub fn print_into(bash: &mut Command, output: PipeWriter) -> io::Result<PipeReader> {
    let (trouble, own) = io::pipe()?;
    bash.stdin(Stdio::null()).stdout(Stdio::null()).stderr(own);
    let n = output.as_raw_fd();
    // -p: the user's `$BASH_ENV` is for the real one
    let exec = format!("exec \"$@\" >&{n} 2>&{n} {n}>&-");
    bash.args(["-p", "-c", &exec, "bash"]);
    // SAFETY: one system call between fork and exec
    unsafe {
        bash.pre_exec(move || {
            // For the new process only: other programs that start now don't get it
            rustix::io::fcntl_setfd(&output, rustix::io::FdFlags::empty())?;
            Ok(())
        });
    }
    Ok(trouble)
}

/// With the folders that were made
struct Args(Vec<OsString>, BTreeSet<PathBuf>);

impl Args {
    fn path(&mut self, option: &str, from: &Path, to: &Path) {
        self.0.extend([option.into(), from.into(), to.into()]);
    }

    /// Those between a closed folder and something open in it. Like the closed one they can't be listed
    fn folders(&mut self, closed: &Path, open: &Path) {
        let between = open.ancestors().skip(1);
        let between: Vec<&Path> = between.take_while(|dir| *dir != closed).collect();
        for dir in between.into_iter().rev() {
            if self.1.insert(dir.to_path_buf()) {
                self.0.extend(["--perms", "0111", "--dir"].map(Into::into));
                self.0.push(dir.into());
            }
        }
    }
}

fn cover(args: &mut Args, reach: &Reach, path: &Path) {
    let with = reach.closed_file.unwrap_or(Path::new("/dev/null"));
    args.path("--ro-bind-try", with, path);
}

/// Sockets of other programs in a temporary folder and in the folders in it
fn sockets_in(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten().take(2000) {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_socket() {
            found.push(entry.path());
        } else if kind.is_dir() && depth > 1 {
            found.extend(sockets_in(&entry.path(), depth - 1));
        }
    }
    found
}

/// Whether this open folder is opened by what is in it, because something in it is closed
pub fn is_split(way: Way, rules: &[Rule], dir: &Path, write: bool) -> bool {
    let is: fn(Open) -> bool = match write {
        true => |open| open.write,
        false => |open| open.read,
    };
    let tree = Tree::new(rules);
    matches!(way, Way::Landlock(_))
        && is(tree.at(dir))
        && !tree.open(is).iter().any(|open| dir.starts_with(open))
}

/// The file for [`Reach::closed_file`], in capy's folder
pub fn closed_file(capy: &Path) -> Option<PathBuf> {
    let path = capy.join("run/closed");
    if !path.exists() {
        crate::paths::create_private_dir_all(path.parent()?).ok()?;
        crate::paths::open_append_private(&path).ok()?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).ok()?;
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project there, on a USB disk for example, has open sockets like any other
    #[test]
    fn a_project_in_run_is_mounted_once() {
        let in_run = fs::read_dir("/run").into_iter().flatten().flatten();
        let mut in_run = in_run.filter(|e| e.file_type().is_ok_and(|kind| kind.is_dir()));
        let Some(dir) = in_run.next().map(|e| e.path()) else {
            crate::not_tested::not_tested("nothing in /run");
            return;
        };
        let reach = |rules, sockets| {
            let reach = Reach {
                rules,
                sockets,
                no_sockets: &[],
                own_agent: None,
                pinned: &[],
                temps: &[],
                closed_file: None,
                no_network: false,
            };
            let args = view(&reach);
            let mounts = args
                .windows(3)
                .filter(|args| args[0] == "--bind-try" && args[2] == *dir);
            mounts.count()
        };
        let project = std::slice::from_ref(&dir);
        let open = [Rule::open(&dir, true)];
        assert_eq!(reach(&open, project), 1);
        // Only its sockets are open
        assert_eq!(reach(&[], project), 1);
    }
}
