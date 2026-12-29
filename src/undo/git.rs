//! Running git for the record: with a time limit, without any setting that could change bytes or run a program, and with
//! nothing of the user's `GIT_…` variables.

use std::cell::RefCell;
use std::ffi::OsString;
use std::io::{self, BufReader, Read, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use super::recorder::patience;
use crate::group;

/// The longest that reading one content may take
const READ: Duration = Duration::from_secs(10);

/// How long something may take
#[derive(Debug, Clone)]
pub struct Until {
    at: Instant,
    /// Nobody wants to know any more
    given_up: Arc<AtomicBool>,
}

impl Until {
    pub fn within(time: Duration) -> Self {
        Self::unless(time, &Arc::default())
    }

    /// The same, but it is over as soon as this is set
    pub fn unless(time: Duration, given_up: &Arc<AtomicBool>) -> Self {
        Self {
            at: Instant::now() + time,
            given_up: given_up.clone(),
        }
    }

    fn is_over(&self) -> bool {
        self.given_up.load(Ordering::Relaxed) || Instant::now() >= self.at
    }
}

/// How often to look at that
const LOOK: Duration = Duration::from_millis(50);

/// Why git gave no answer
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    NotInstalled,
    Slow,
    /// More files than anybody wants to record
    TooLarge,
    Failed(String),
}

impl Problem {
    /// For the user, after "what they changed stays:"
    pub fn text(&self) -> &'static str {
        match self {
            Problem::NotInstalled => "git isn't installed",
            Problem::Slow => "recording it took too long",
            Problem::TooLarge => "this folder is too large",
            Problem::Failed(_) => "git couldn't record it",
        }
    }
}

/// git, without anything from capy's environment that would send it somewhere else. `write`: the only folder that it may
/// change. It works in `at`
fn plain(at: &Path, write: Option<&Path>) -> Command {
    with_settings(closed_in(at, write), at)
}

fn with_settings(mut git: Command, at: &Path) -> Command {
    git.current_dir(at);
    for (name, _) in std::env::vars_os() {
        if name.as_bytes().starts_with(b"GIT_") {
            git.env_remove(name);
        }
    }
    git.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        // A clone that has only a part of the objects would load the others from the network
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("LC_ALL", "C");
    for setting in [
        // A program of the project's
        "core.fsmonitor=false",
        "core.hooksPath=/dev/null",
    ] {
        git.arg("-c").arg(setting);
    }
    git
}

/// It runs in a sandbox of its own, where the system has one, also when commands don't. The settings above are the first
/// wall against whatever a project makes git do, and this is the second. It leads a process group, so that all of it can be
/// stopped
#[cfg(target_os = "macos")]
fn closed_in(_at: &Path, write: Option<&Path>) -> Command {
    use crate::sandbox::{macos, rules::Rule};
    let program = program().unwrap_or(Path::new("git"));
    if macos::works().is_err() {
        return in_a_group(program);
    }
    let real = write.map(|dir| dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()));
    let rules: Vec<Rule> = real.iter().map(|dir| Rule::open(dir, true)).collect();
    let profile = macos::Profile {
        rules: &rules,
        sockets: &[],
        no_sockets: &[],
        own_agent: None,
        keys: &[],
        pinned: &[],
        groups: &[],
        above: &[],
    };
    let mut git = in_a_group(Path::new(macos::PROGRAM));
    git.arg("-p")
        .arg(profile.text() + "(deny network*)\n")
        .arg(program);
    git
}

#[cfg(target_os = "linux")]
fn closed_in(at: &Path, write: Option<&Path>) -> Command {
    use crate::sandbox::linux::{self, Way};
    // The first that works here, for git without a network as well
    static WAY: LazyLock<Option<Way>> = LazyLock::new(|| {
        let way = linux::find().ok()?;
        let mut ask = held(way, Path::new("/"), None);
        let answer = crate::start::output(ask.arg("version"));
        let works = answer.is_ok_and(|answer| answer.status.success());
        if !works {
            tracing::info!("git for /undo runs without a sandbox: {way:?} doesn't start it");
        }
        works.then_some(way)
    });
    match *WAY {
        Some(way) => held(way, at, write),
        None => in_a_group(Path::new("git")),
    }
}

/// It leads a session of its own, which is a process group too
#[cfg(target_os = "linux")]
fn held(way: crate::sandbox::linux::Way, at: &Path, write: Option<&Path>) -> Command {
    use crate::sandbox::{linux::Reach, rules::Rule};
    let real = write.map(|dir| dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()));
    let rules: Vec<Rule> = real.iter().map(|dir| Rule::open(dir, true)).collect();
    // bubblewrap leaves out what is in `/run`, but some systems have other disks there: `/run/media/name/disk`
    let in_run = at
        .ancestors()
        .find(|dir| dir.parent() == Some(Path::new("/run")));
    let pinned: Vec<PathBuf> = in_run.iter().map(|dir| dir.to_path_buf()).collect();
    let reach = Reach {
        rules: &rules,
        sockets: &[],
        no_sockets: &[],
        own_agent: None,
        pinned: &pinned,
        temps: &[],
        closed_file: None,
        no_network: true,
    };
    way.command(&reach, "git".as_ref())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn closed_in(_at: &Path, _write: Option<&Path>) -> Command {
    in_a_group(Path::new("git"))
}

fn in_a_group(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.process_group(0);
    command
}

/// On a Mac `/usr/bin/git` only looks for the real one, which takes longer than most questions. And without the developer
/// tools all it does is open a window that offers them. None: that is so here
#[cfg(target_os = "macos")]
fn program() -> Option<&'static Path> {
    static REAL: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = std::env::split_paths(&path);
        if dirs.find(|dir| dir.join("git").exists()) != Some("/usr/bin".into()) {
            return Some("git".into());
        }
        let ask = |program: &str, args: &[&str]| {
            let mut ask = Command::new(program);
            let answer = crate::start::output(ask.args(args)).ok()?;
            answer.status.success().then_some(answer.stdout)
        };
        ask("/usr/bin/xcode-select", &["-p"])?;
        let real = ask("/usr/bin/xcrun", &["-f", "git"]);
        let real = real.map(|path| PathBuf::from(OsString::from_vec(path.trim_ascii().to_vec())));
        Some(real.filter(|path| path.is_file()).unwrap_or("git".into()))
    });
    let real = REAL.as_deref()?;
    // The tools may have been updated meanwhile
    let is_there = real.is_relative() || real.exists();
    Some(if is_there { real } else { Path::new("git") })
}

#[cfg(not(target_os = "macos"))]
fn program() -> Option<&'static Path> {
    Some(Path::new("git"))
}

/// git as the project has it, for questions only
pub fn in_project(dir: &Path) -> Command {
    plain(dir, None)
}

/// A new git folder of capy's own
pub fn init(dir: &Path) -> Command {
    let mut git = plain(dir, Some(dir));
    git.env("GIT_DEFAULT_HASH", "sha1")
        .args(["init", "-q", "--bare", "--template=", "."]);
    git
}

/// The user's repository around a folder
#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    pub top: PathBuf,
    /// Where its objects are, if they are named like ours
    pub objects: Option<PathBuf>,
    pub index: PathBuf,
    /// The log of HEAD
    pub log: PathBuf,
    pub exclude: PathBuf,
    /// Programs that git runs. None: the folder is a link to somewhere else
    pub hooks: Option<PathBuf>,
    /// Its own setting of `core.excludesFile`
    pub excludes_file: Option<OsString>,
}

impl Project {
    /// None: there is no repository, or none that git wants to work with
    pub fn find(root: &Path, until: &Until) -> Result<Option<Self>, Problem> {
        if program().is_none() {
            return Err(Problem::NotInstalled);
        }
        let mut ask = in_project(root);
        ask.args(["rev-parse", "--show-toplevel", "--git-common-dir"]);
        for path in ["index", "logs/HEAD", "info/exclude"] {
            ask.args(["--git-path", path]);
        }
        ask.arg("--show-object-format");
        let answer = match output(ask, None, until) {
            Ok(answer) => answer,
            // This isn't a repository. Or git is there and doesn't work, as on a Mac without the developer tools
            Err(Problem::Failed(_)) => {
                output(version(), None, until).map_err(|problem| match problem {
                    Problem::Failed(_) => Problem::NotInstalled,
                    problem => problem,
                })?;
                return Ok(None);
            }
            Err(problem) => return Err(problem),
        };
        let lines: Vec<&[u8]> = answer.trim_ascii_end().split(|b| *b == b'\n').collect();
        let [top, common, index, log, exclude, format] = lines[..] else {
            // A line break in the path
            return Ok(None);
        };
        let path = |bytes: &[u8]| root.join(OsString::from_vec(bytes.to_vec()));
        let common = path(common);
        let hooks = common.canonicalize().ok().map(|dir| dir.join("hooks"));
        let mut ask = in_project(root);
        ask.args(["config", "--type=path", "--get", "core.excludesFile"]);
        let excludes_file = output(ask, None, until).ok();
        let excludes_file = excludes_file.map(|name| name.trim_ascii_end().to_vec());
        Ok(Some(Self {
            top: path(top),
            // An older git doesn't know the question, nor the other format
            objects: (format != b"sha256").then(|| common.join("objects")),
            index: path(index),
            log: path(log),
            exclude: path(exclude),
            hooks: hooks.filter(|dir| !dir.is_symlink()),
            excludes_file: excludes_file
                .filter(|name| !name.is_empty())
                .map(OsString::from_vec),
        }))
    }
}

fn version() -> Command {
    let mut git = plain(Path::new("/"), None);
    git.arg("version");
    git
}

/// git on a folder of capy's own (`dir`), with the files of the project (`top`)
#[derive(Debug, Clone)]
pub struct Own {
    pub dir: PathBuf,
    pub top: PathBuf,
    pub project: Option<Project>,
}

impl Own {
    pub fn git(&self) -> Command {
        let mut git = plain(&self.top, Some(&self.dir));
        git.env("GIT_DIR", &self.dir)
            .env("GIT_WORK_TREE", &self.top)
            .env("GIT_INDEX_FILE", self.dir.join("index"));
        for setting in [
            "core.autocrlf=false",
            "core.safecrlf=false",
            "core.fileMode=true",
            "core.symlinks=true",
            "core.trustctime=true",
            "core.checkStat=default",
            "core.untrackedCache=false",
            "core.splitIndex=false",
            "core.precomposeUnicode=false",
            "core.sparseCheckout=false",
            "index.sparse=false",
            // What has to be safe is written once more by capy itself
            "core.fsync=none",
            "core.looseCompression=1",
        ] {
            git.arg("-c").arg(setting);
        }
        let excludes = self.project.as_ref();
        if let Some(file) = excludes.and_then(|project| project.excludes_file.as_ref()) {
            let mut setting = OsString::from("core.excludesFile=");
            setting.push(file);
            git.arg("-c").arg(setting);
        }
        git
    }

    /// The same, and it finds the project's objects too. Not for writing contents: the project can drop its own any time
    pub fn git_with_project(&self) -> Command {
        let mut git = self.git();
        let project = self.project.as_ref();
        if let Some(objects) = project.and_then(|project| project.objects.as_ref()) {
            git.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", quoted(objects));
        }
        git
    }
}

/// For a variable that holds a list of paths with `:` between them
fn quoted(path: &Path) -> OsString {
    let bytes = path.as_os_str().as_bytes();
    if !bytes.contains(&b':') && !bytes.starts_with(b"\"") {
        return path.into();
    }
    let mut quoted = vec![b'"'];
    for byte in bytes {
        if matches!(byte, b'"' | b'\\') {
            quoted.push(b'\\');
        }
        quoted.push(*byte);
    }
    quoted.push(b'"');
    OsString::from_vec(quoted)
}

/// `git` leads a process group: see [`closed_in`]
fn spawn(git: &mut Command, complaints: Stdio) -> Result<Child, Problem> {
    git.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(complaints);
    crate::start::spawn(git).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => Problem::NotInstalled,
        _ => Problem::Failed(e.to_string()),
    })
}

/// Until it is dropped. Then nothing of it is left
struct Running(Arc<Mutex<Child>>);

/// Those of this process, also some that are over
type All = Vec<Weak<Mutex<Child>>>;
static ALL: Mutex<All> = Mutex::new(Vec::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Running {
    fn start(git: &mut Command, complaints: Stdio) -> Result<Self, Problem> {
        // Until it is in the list: stop_all has to find it, or keep it from starting
        let mut all = lock(&ALL);
        let child = Arc::new(Mutex::new(spawn(git, complaints)?));
        all.retain(|other| other.strong_count() > 0);
        all.push(Arc::downgrade(&child));
        Ok(Self(child))
    }

    fn child(&self) -> MutexGuard<'_, Child> {
        lock(&self.0)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut child = self.child();
        // Not waited for yet, so the number is still its own
        if matches!(child.try_wait(), Ok(None)) {
            group::end(&mut child);
        }
    }
}

/// While this is there, no git runs for the record, and none starts
pub struct Stopped(#[expect(dead_code, reason = "it is only held")] MutexGuard<'static, All>);

/// For a process that ends, or becomes another program. A git that went on would write into the store while the next
/// capy already uses it
pub fn stop_all() -> Stopped {
    let all = lock(&ALL);
    stop(&all);
    Stopped(all)
}

fn stop(all: &All) {
    let running: Vec<_> = all.iter().filter_map(Weak::upgrade).collect();
    // Nobody else waits for them while these are locked
    let mut children: Vec<_> = running.iter().map(|child| lock(child)).collect();
    let still = children.iter_mut().filter_map(|child| {
        let runs = matches!(child.try_wait(), Ok(None));
        group::of(child.id()).filter(|_| runs)
    });
    let groups: Vec<_> = still.collect();
    for &group in &groups {
        group::kill(group);
    }
    group::kill_rest_within(&groups, group::REST);
    // After an exec nobody would ask for them any more
    for child in &mut children {
        let _ = child.try_wait();
    }
}

/// What it prints, if it succeeds in time
pub fn output(mut git: Command, input: Option<&[u8]>, until: &Until) -> Result<Vec<u8>, Problem> {
    let running = Running::start(&mut git, Stdio::piped())?;
    let mut stdin = running.child().stdin.take().expect("piped");
    let mut stdout = running.child().stdout.take().expect("piped");
    let stderr = running.child().stderr.take().expect("piped");
    std::thread::scope(|scope| {
        scope.spawn(move || {
            // It may not want all of it
            let _ = stdin.write_all(input.unwrap_or_default());
        });
        let errors = scope.spawn(move || {
            let mut text = Vec::new();
            let mut stderr = stderr;
            let _ = stderr.by_ref().take(4096).read_to_end(&mut text);
            let _ = io::copy(&mut stderr, &mut io::sink());
            text
        });
        let (done, is_done) = channel();
        scope.spawn(move || {
            let mut text = Vec::new();
            let read = stdout.read_to_end(&mut text);
            let _ = done.send(read.map(|_| text));
        });
        let text = loop {
            match is_done.recv_timeout(LOOK) {
                Err(RecvTimeoutError::Timeout) if !until.is_over() => {}
                text => break text,
            }
        };
        if text.is_err() || until.is_over() {
            // The threads end with it
            drop(running);
            return Err(Problem::Slow);
        }
        let status = loop {
            let ended = running.child().try_wait();
            match ended {
                Ok(None) if !until.is_over() => std::thread::sleep(Duration::from_millis(1)),
                Ok(status) => break status,
                Err(e) => return Err(Problem::Failed(e.to_string())),
            }
        };
        drop(running);
        let errors = errors.join().unwrap_or_default();
        match (status, text) {
            (None, _) => Err(Problem::Slow),
            (Some(status), Ok(Ok(text))) if status.success() => Ok(text),
            (Some(status), _) => {
                let errors = String::from_utf8_lossy(&errors);
                Err(Problem::Failed(format!("{status}: {}", errors.trim())))
            }
        }
    })
}

/// Reads contents out of git, with one process for many of them
pub struct Blobs {
    own: Own,
    batch: RefCell<Option<Batch>>,
}

struct Batch {
    ask: ChildStdin,
    answers: Receiver<Option<Vec<u8>>>,
    // Last, so that it goes when nobody writes to it any more
    _running: Running,
}

impl Blobs {
    pub fn new(own: Own) -> Self {
        Self {
            own,
            batch: RefCell::default(),
        }
    }

    pub fn get(&self, id: &str) -> io::Result<Vec<u8>> {
        let missing = || io::Error::new(io::ErrorKind::NotFound, "git doesn't have it");
        let mut batch = self.batch.borrow_mut();
        if batch.is_none() {
            *batch = Batch::start(&self.own).ok();
        }
        let running = batch.as_mut().ok_or_else(missing)?;
        let answer = running
            .ask
            .write_all(format!("{id}\n").as_bytes())
            .map_err(|_| RecvTimeoutError::Disconnected)
            .and_then(|()| running.answers.recv_timeout(patience(READ)));
        match answer {
            Ok(content) => content.ok_or_else(missing),
            Err(_) => {
                *batch = None;
                Err(io::Error::other("git gave no answer"))
            }
        }
    }

    /// Until the next question
    pub fn rest(&self) {
        self.batch.take();
    }
}

impl Batch {
    fn start(own: &Own) -> Result<Self, Problem> {
        let mut git = own.git_with_project();
        git.args(["cat-file", "--batch"]);
        // Nobody reads what it complains about. Not a pipe that is closed: git would end by its first word, and it says
        // some about things that don't matter here
        let running = Running::start(&mut git, Stdio::null())?;
        let ask = running.child().stdin.take().expect("piped");
        let mut stdout = BufReader::new(running.child().stdout.take().expect("piped"));
        let (tell, answers) = sync_channel(1);
        std::thread::spawn(move || {
            while let Ok(answer) = answer(&mut stdout) {
                if tell.send(answer).is_err() {
                    return;
                }
            }
        });
        Ok(Self {
            ask,
            answers,
            _running: running,
        })
    }
}

/// `<id> blob <size>`, the content and a line break. Or `<id> missing`
fn answer(from: &mut impl io::BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut head = Vec::new();
    if from.read_until(b'\n', &mut head)? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let head = String::from_utf8_lossy(&head);
    let mut words = head.split_whitespace().skip(1);
    let kind = words.next();
    let Some(size) = words.next().and_then(|size| size.parse::<usize>().ok()) else {
        return Ok(None);
    };
    let mut content = vec![0; size + 1];
    from.read_exact(&mut content)?;
    content.pop();
    Ok((kind == Some("blob")).then_some(content))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_in_a_list_is_quoted_when_it_has_to_be() {
        assert_eq!(quoted(Path::new("/a b/c")), "/a b/c");
        assert_eq!(quoted(Path::new("/a:b\"c")), "\"/a:b\\\"c\"");
    }

    /// With each sandbox that works here
    fn in_each(test: impl Fn(&dyn Fn(&Path, Option<&Path>) -> Command)) {
        #[cfg(target_os = "macos")]
        match crate::sandbox::macos::works() {
            Ok(()) => test(&plain),
            Err(_) => crate::not_tested::no_sandbox("sandbox-exec"),
        }
        #[cfg(target_os = "linux")]
        for way in crate::sandbox::linux::ways_or_say_so() {
            eprintln!("with {}", way.name());
            test(&|at, write| with_settings(held(way, at, write), at));
        }
    }

    /// Whatever a project gets git to do: it changes nothing outside the record, and reaches nobody
    #[test]
    fn it_can_write_only_into_the_record() {
        in_each(|git| {
            let dir = tempfile::tempdir().unwrap();
            let (own, other) = (dir.path().join("own"), dir.path().join("other"));
            std::fs::create_dir(&own).unwrap();
            std::fs::create_dir(&other).unwrap();
            let until = &Until::within(patience(READ));
            let run = |write: Option<&Path>, script: &str| {
                let mut git = git(dir.path(), write);
                git.args(["-c", &format!("alias.x=!{script}"), "x"]);
                output(git, None, until)
            };
            assert!(run(Some(&own), "echo a > own/a").is_ok());
            assert_eq!(std::fs::read(own.join("a")).unwrap(), b"a\n");
            assert!(run(Some(&own), "echo a > other/a").is_err());
            assert!(run(None, "echo a > own/b").is_err());
            assert!(run(Some(&own), "echo a > a").is_err());
            assert!(!other.join("a").exists() && !own.join("b").exists());
            // Landlock knows the network from Linux 6.7 on
            #[cfg(target_os = "linux")]
            if !crate::sandbox::linux::closes_tcp() {
                return;
            }
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = server.local_addr().unwrap().port();
            let call = format!("bash -c 'echo > /dev/tcp/127.0.0.1/{port}'");
            assert!(run(None, &call).is_err());
        });
    }

    /// All that it started goes with it, also from a sandbox
    #[test]
    fn a_slow_git_is_stopped_with_what_it_started() {
        in_each(|git| {
            let dir = tempfile::tempdir().unwrap();
            let mut slow = git(dir.path(), Some(dir.path()));
            let wait = "touch began; until [ -e go ]; do sleep 0.01; done; touch ended #";
            slow.args(["-c", &format!("alias.x=!{wait}"), "x"]);
            let until = Until::within(Duration::from_secs(60));
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    while !dir.path().join("began").exists() && !until.is_over() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    until.given_up.store(true, Ordering::Relaxed);
                });
                assert_eq!(output(slow, None, &until), Err(Problem::Slow));
            });
            assert!(dir.path().join("began").exists());
            // If it still ran, it would end now
            std::fs::write(dir.path().join("go"), "").unwrap();
            std::thread::sleep(Duration::from_millis(500));
            assert!(!dir.path().join("ended").exists());
        });
    }

    #[test]
    fn those_that_run_end_with_the_process() {
        // A list of its own: the other tests have theirs running
        let start = |script: &str| {
            let mut git = in_a_group(Path::new("bash"));
            Running(Arc::new(Mutex::new(
                spawn(git.args(["-c", script]), Stdio::null()).unwrap(),
            )))
        };
        let (runs, over) = (start("sleep 600 & sleep 600"), start(""));
        let mut said = runs.child().stdout.take().unwrap();
        over.child().wait().unwrap();
        stop(&vec![
            Arc::downgrade(&runs.0),
            Weak::new(),
            Arc::downgrade(&over.0),
        ]);
        // It ends when nothing of the group holds the pipe any more
        assert_eq!(said.read_to_end(&mut Vec::new()).unwrap(), 0);
        assert!(!runs.child().wait().unwrap().success());
        assert!(over.child().wait().unwrap().success());
    }

    #[test]
    fn a_slow_program_is_stopped() {
        let mut slow = in_a_group(Path::new("bash"));
        slow.args(["-c", "sleep 600 & sleep 600"]);
        let since = Instant::now();
        let answer = output(slow, None, &Until::within(Duration::from_millis(50)));
        assert_eq!(answer, Err(Problem::Slow));
        // Otherwise it would have waited for the sleeps, which hold the pipe
        assert!(since.elapsed() < Duration::from_secs(300));
    }

    #[test]
    fn a_missing_git_and_a_failing_one_are_told_apart() {
        let until = &Until::within(Duration::from_secs(60));
        let missing = Command::new("no-such-git-here");
        assert_eq!(output(missing, None, until), Err(Problem::NotInstalled));
        let mut failing = Command::new("bash");
        failing.args(["-c", "echo out; echo why >&2; exit 3"]);
        let Err(Problem::Failed(text)) = output(failing, None, until) else {
            panic!()
        };
        assert!(text.ends_with("why"), "{text}");
    }
}
