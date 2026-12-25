//! What commands and file tools can reach: the project, temporary folders, tools and their caches, and what the user
//! opened. The rest of the user's files is closed, and secrets are missing from the environment
//! (docs/design/sandbox.md).
//!
//! It is a fence, not a prison: it stops accidents, curious commands and most bad scripts, not someone who aims at capy.
//!
//! [`Sandbox`] is a session's handle. For each call it makes a [`Plan`], which holds the rules as they are at that
//! moment. The file tools ask the plan ([`Plan::check`], files.rs), and a command runs in the system's sandbox, whose
//! profile is made from the same rules (macos.rs). Linux has none yet: there everything is as if it were switched off.

pub mod env;
pub mod files;
pub mod groups;
pub mod hooks;
pub mod macos;
pub mod notes;
pub mod places;
pub mod project;
pub mod rules;
pub mod settings;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

pub use groups::Group;
use groups::{Keys, Opened};
use places::Places;
use project::Project;
use rules::{Rule, Why, decide, real};
use settings::Settings;

/// Something the user can open
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum What {
    /// A real path
    Path(PathBuf),
    Group(Group),
    Variable(String),
}

/// How long something stays open
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Until {
    /// Until this reply ends
    Once,
    Thread,
    /// For all threads in this repository and its worktrees
    Project,
    Always,
}

impl Until {
    pub fn words(self) -> &'static str {
        match self {
            Self::Once => "until this reply ends",
            Self::Thread => "in this thread",
            Self::Project => "in this project",
            Self::Always => "always",
        }
    }
}

/// Something that is open, for clients and in the journal
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Opening {
    /// An absolute path, a group's name or `$NAME`
    pub what: String,
    #[serde(default)]
    pub write: bool,
    pub until: Until,
}

/// The sandbox as clients show it
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Info {
    pub state: State,
    /// Why there is none
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The project's folder. None: there is no project
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default)]
    pub open: Vec<Opening>,
    /// `sandbox.toml` can't be read
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    On,
    /// Off in this thread
    Off,
    /// `enabled = false` in `sandbox.toml`
    OffForGood,
    /// It can't work here
    #[serde(other)]
    Unavailable,
}

/// What the rules depend on besides the thread. Taken from the environment once, so tests can make their own
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// `$HOME`, and the account's home folder if that is another one. Real paths
    pub homes: Vec<PathBuf>,
    /// capy's folder, then the folders of its sockets
    pub capy: Vec<PathBuf>,
    /// `$PATH`
    pub path: Vec<PathBuf>,
    /// `$TMPDIR`
    pub temp: Option<PathBuf>,
    pub gnupg: Option<PathBuf>,
    /// `$DOCKER_HOST`
    pub docker: Option<String>,
    pub ssh_agent: Option<PathBuf>,
    /// More folders of tools: `$RUSTUP_HOME`, and the user's skills
    pub tools: Vec<PathBuf>,
    /// The variables with the keys that capy itself uses
    pub own_keys: Vec<String>,
}

impl Facts {
    pub fn from_env(capy: &crate::paths::Home, own_keys: Vec<String>) -> Self {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        let path = |name: &str| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
        let mut homes = Vec::new();
        for home in [path("HOME"), account_home()].into_iter().flatten() {
            let home = real(&home).unwrap_or(home);
            // Everything is below "/": a user without a home folder
            if home.parent().is_some() && !homes.contains(&home) {
                homes.push(home);
            }
        }
        let mut dirs = vec![capy.root().to_path_buf()];
        dirs.extend(crate::paths::fallback_socket_dirs());
        let dirs = dirs.into_iter().map(|dir| real(&dir).unwrap_or(dir));
        Self {
            homes,
            capy: dirs.collect(),
            path: var("PATH")
                .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
                .unwrap_or_default()
                .into_iter()
                .filter(|dir| dir.is_absolute())
                .collect(),
            temp: path("TMPDIR"),
            gnupg: path("GNUPGHOME"),
            docker: std::env::var("DOCKER_HOST").ok(),
            ssh_agent: path(env::SSH_AGENT),
            tools: path("RUSTUP_HOME").into_iter().collect(),
            own_keys,
        }
    }
}

#[cfg(unix)]
fn account_home() -> Option<PathBuf> {
    let user = nix::unistd::User::from_uid(nix::unistd::getuid()).ok()??;
    Some(user.dir).filter(|dir| dir.is_absolute())
}

#[cfg(not(unix))]
fn account_home() -> Option<PathBuf> {
    None
}

/// Whether the system can close anything
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum System {
    Works,
    /// capy runs in a sandbox itself, and there can't be one in another. The file tools and the environment still
    /// follow the rules
    Inside,
    /// Everything is as without a sandbox
    None(&'static str),
}

const NOT_YET: &str = "capy has none for this system yet";
const FAILED: &str = "sandbox-exec, which capy needs for it, doesn't work on this system";
const INSIDE: &str = "capy already runs inside one";

/// A session's sandbox. Clones share what is open
#[derive(Clone)]
pub struct Sandbox {
    /// None: there is none, and nobody asks for one (tests)
    inner: Option<Arc<Inner>>,
    /// Open for one call besides
    extra: Vec<Opening>,
    ask: Ask,
}

/// Whom a closed thing is a matter for
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// The model may ask the user with `request_access`
    User,
    /// It is a sub-agent
    Report,
    /// `capy -p`
    Nobody,
}

struct Inner {
    facts: Facts,
    cwd: PathBuf,
    project: Option<Project>,
    places: Places,
    system: System,
    state: Mutex<Open>,
}

#[derive(Default)]
struct Open {
    /// For this reply and this thread
    openings: Vec<Opening>,
    /// Switched in this thread, whatever `sandbox.toml` says
    on: Option<bool>,
    /// Only for this turn: `capy -p --no-sandbox`
    off_once: bool,
    temp: Option<PathBuf>,
}

impl Sandbox {
    pub fn none() -> Self {
        Self {
            inner: None,
            extra: Vec::new(),
            ask: Ask::User,
        }
    }

    /// The sandbox for a thread in `cwd`, as far as this system has one
    pub fn new(cwd: &Path, facts: Facts) -> Self {
        let system = match cfg!(target_os = "macos") {
            false => System::None(NOT_YET),
            true => match macos::works() {
                Ok(()) => System::Works,
                Err(macos::Broken::Inside) => System::Inside,
                Err(macos::Broken::Failed) => System::None(FAILED),
            },
        };
        Self::with_system(cwd, facts, system)
    }

    /// The rules without the system's part, on every system
    #[cfg(test)]
    pub fn rules_only(cwd: &Path, facts: Facts) -> Self {
        Self::with_system(cwd, facts, System::Inside)
    }

    /// As one that works, on every system. Nothing may be run in it
    #[cfg(test)]
    pub fn pretended(cwd: &Path, facts: Facts) -> Self {
        Self::with_system(cwd, facts, System::Works)
    }

    fn with_system(cwd: &Path, facts: Facts, system: System) -> Self {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let project = project::find(&cwd, &facts.homes);
        let places = Places::new(&facts, project.as_ref());
        Self {
            inner: Some(Arc::new(Inner {
                facts,
                cwd,
                project,
                places,
                system,
                state: Mutex::default(),
            })),
            ..Self::none()
        }
    }

    /// The same one, for a call that gets something besides
    pub fn with(&self, extra: Vec<Opening>) -> Self {
        Self {
            extra,
            ..self.clone()
        }
    }

    pub fn asking(&self, ask: Ask) -> Self {
        Self {
            ask,
            ..self.clone()
        }
    }

    fn state(&self) -> Option<MutexGuard<'_, Open>> {
        let inner = self.inner.as_ref()?;
        Some(inner.state.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn settings(&self) -> Settings {
        let capy = self
            .inner
            .as_ref()
            .and_then(|inner| inner.facts.capy.first());
        capy.map_or_else(Settings::default, |capy| Settings::load(capy))
    }

    /// Commands and file tools are held back
    pub fn is_on(&self) -> bool {
        self.mode(&self.settings()) == Mode::Full
    }

    /// Something can be opened: the file tools follow the rules, if not the commands
    pub fn has_rules(&self) -> bool {
        self.mode(&self.settings()) != Mode::Off
    }

    fn mode(&self, settings: &Settings) -> Mode {
        let (Some(inner), Some(state)) = (&self.inner, self.state()) else {
            return Mode::Off;
        };
        match inner.system {
            System::None(_) => Mode::Off,
            _ if state.off_once || !state.on.unwrap_or(settings.enabled) => Mode::Off,
            System::Inside => Mode::Rules,
            System::Works => Mode::Full,
        }
    }

    pub fn info(&self) -> Option<Info> {
        let inner = self.inner.as_ref()?;
        let settings = self.settings();
        let ((off_once, on), open) = {
            let state = self.state()?;
            ((state.off_once, state.on), state.openings.clone())
        };
        let (state, reason) = match inner.system {
            System::None(why) => (State::Unavailable, Some(why.to_string())),
            _ if off_once || on == Some(false) => (State::Off, None),
            _ if on.is_none() && !settings.enabled => (State::OffForGood, None),
            System::Inside => (State::Unavailable, Some(INSIDE.to_string())),
            System::Works => (State::On, None),
        };
        let mut all = open;
        all.extend(self.lasting(&settings));
        Some(Info {
            state,
            reason,
            project: inner.project.as_ref().map(|p| self.shown(&p.root)),
            open: all,
            problem: settings.problem,
        })
    }

    /// What `sandbox.toml` opens here
    fn lasting(&self, settings: &Settings) -> Vec<Opening> {
        let key = self.inner.as_ref().and_then(|inner| inner.project.as_ref());
        let of = |entry: &settings::Entry, until| {
            let what = self.stored(entry, settings)?;
            Some(Opening {
                what: what.text(),
                write: entry.write,
                until,
            })
        };
        let project = settings.project.iter();
        let project = project.filter(|entry| key.is_some_and(|project| project.key == entry.path));
        let always = settings.always.iter();
        project
            .filter_map(|entry| of(entry, Until::Project))
            .chain(always.filter_map(|entry| of(entry, Until::Always)))
            .collect()
    }

    /// What an entry of `sandbox.toml` opens. A command may have put a link where something is open for writing, and
    /// that opens nothing else: what it leads to would be open from the next command on
    fn stored(&self, entry: &settings::Entry, settings: &Settings) -> Option<What> {
        let inner = self.inner.as_ref()?;
        let mut writable = inner.places.roots.clone();
        writable.extend(inner.places.temps.iter().cloned());
        let entries = settings.always.iter().chain(&settings.project);
        for entry in entries.filter(|entry| entry.write) {
            let path = |path: &Path| Some(path.to_path_buf());
            if let Ok(What::Path(path)) = self.parse_by(&entry.what, path) {
                writable.push(path);
            }
        }
        let unplanted = |path: &Path| {
            Some(rules::real_unless_planted(path, &writable).unwrap_or_else(|| path.to_path_buf()))
        };
        self.parse_by(&entry.what, unplanted).ok()
    }

    /// Without a project everything but temporary folders and caches is closed
    pub fn has_no_project(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.project.is_none())
    }

    pub fn is_inside_another(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.system == System::Inside)
    }

    /// Commands of this thread get a temporary folder of their own, named after it
    pub fn set_thread(&self, id: &str) {
        let digits: Vec<char> = id.chars().filter(char::is_ascii_alphanumeric).collect();
        let name: String = digits[digits.len().saturating_sub(10)..].iter().collect();
        let (Some(inner), Some(mut state)) = (&self.inner, self.state()) else {
            return;
        };
        // Below `/tmp`: a socket's path must be short, and Python goes to `/tmp` itself when it would be too long
        let base = inner.places.temps.first();
        state.temp = base.map(|base| base.join(format!("capy-t-{name}")));
    }

    /// Read what the user or the model wrote: a path, a group or `$NAME`. The error is for people
    pub fn parse(&self, text: &str) -> Result<What, String> {
        self.parse_by(text, real)
    }

    fn parse_by(
        &self,
        text: &str,
        real: impl Fn(&Path) -> Option<PathBuf>,
    ) -> Result<What, String> {
        let text = text.trim();
        let text = match text.len() > 1 && text.starts_with(['"', '\'']) {
            true => text[1..].strip_suffix(&text[..1]).unwrap_or(text),
            false => text,
        };
        if text.is_empty() {
            return Err("nothing was named".into());
        }
        // Also what changes the direction of the text around it on the screen
        let odd = |c: char| {
            c.is_control()
                || matches!(c, '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        };
        if text.contains(odd) {
            return Err("that isn't a path".into());
        }
        let home = self.home();
        if let Some(name) = text.strip_prefix('$')
            && !name.contains('/')
            && name != "HOME"
        {
            let name = name.trim_start_matches('{').trim_end_matches('}');
            let fine = !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            return match fine {
                true => Ok(What::Variable(name.to_string())),
                false => Err(format!("{text} isn't the name of a variable")),
            };
        }
        if let Some(group) = Group::find(text) {
            return Ok(What::Group(group));
        }
        let rest = text
            .strip_prefix("~")
            .or(text.strip_prefix("$HOME"))
            .filter(|rest| rest.is_empty() || rest.starts_with('/'));
        let path = match (rest, home) {
            (Some(rest), Some(home)) => home.join(rest.trim_start_matches('/')),
            _ => self.cwd().join(text),
        };
        let path = real(&path).ok_or_else(|| format!("{text} is a link to nothing"))?;
        Ok(What::Path(path))
    }

    fn cwd(&self) -> PathBuf {
        let inner = self.inner.as_ref();
        inner.map_or_else(|| PathBuf::from("."), |inner| inner.cwd.clone())
    }

    fn home(&self) -> Option<&PathBuf> {
        self.inner.as_ref()?.facts.homes.first()
    }

    fn shown(&self, path: &Path) -> String {
        tilde(path, self.home().map(PathBuf::as_path))
    }

    /// As people write it
    pub fn show(&self, what: &What) -> String {
        match what {
            What::Path(path) => self.shown(path),
            other => other.text(),
        }
    }

    pub fn show_text(&self, what: &str) -> String {
        match what.starts_with('/') {
            true => self.shown(Path::new(what)),
            false => what.to_string(),
        }
    }

    /// Whether it may be opened at all. The error says why not
    pub fn may_open(&self, what: &What, write: bool) -> Result<(), String> {
        let What::Path(path) = what else {
            return Ok(());
        };
        let plan = self.plan();
        match plan.decide(path, write) {
            Err(Why::Capy) => Err("capy's own folder can't be opened".into()),
            Err(Why::Keys(group)) => Err(format!(
                "keys can't be opened. `{0}` opens what {0} needs",
                group.name()
            )),
            _ => Ok(()),
        }
    }

    /// The home folder would be open, and everything in it but keys
    pub fn is_whole_home(&self, what: &What) -> bool {
        let homes = self.inner.as_ref().map(|inner| &inner.facts.homes);
        let What::Path(path) = what else {
            return false;
        };
        homes.is_some_and(|homes| homes.iter().any(|home| home.starts_with(path)))
    }

    pub fn is_open(&self, what: &What, write: bool) -> bool {
        let plan = self.plan();
        match what {
            What::Path(path) => plan.decide(path, write).is_ok(),
            What::Group(group) => plan.groups.contains(group),
            What::Variable(name) => !plan.hidden.contains(name),
        }
    }

    /// Open something. The error is for people
    pub fn open(&self, what: &What, write: bool, until: Until) -> Result<Opening, String> {
        self.may_open(what, write)?;
        let write = write && matches!(what, What::Path(_));
        let opening = Opening {
            what: what.text(),
            write,
            until,
        };
        let key = self.inner.as_ref().and_then(|inner| inner.project.as_ref());
        let project = match (until, key) {
            (Until::Project, None) => return Err("there is no project here".into()),
            (Until::Project, Some(project)) => Some(project.key.as_path()),
            _ => None,
        };
        match until {
            Until::Once | Until::Thread => self.restore(opening.clone()),
            Until::Project | Until::Always => {
                let capy = self
                    .inner
                    .as_ref()
                    .and_then(|inner| inner.facts.capy.first());
                let capy = capy.ok_or("there is no sandbox here")?;
                settings::open(capy, project, &opening.what, write).map_err(|e| {
                    format!("couldn't write {}: {e}", self.shown(&settings::file(capy)))
                })?;
            }
        }
        Ok(opening)
    }

    /// Something that is open for this reply or thread, also from the journal
    pub fn restore(&self, opening: Opening) {
        if let Some(mut state) = self.state() {
            let same = |o: &Opening| o.what == opening.what && o.until == opening.until;
            state.openings.retain(|known| !same(known));
            state.openings.push(opening);
        }
    }

    /// Close what was opened under this name. False: nothing was
    pub fn close(&self, opening: &Opening) -> Result<bool, String> {
        if !self.info().is_some_and(|info| {
            let mut open = info.open.iter();
            open.any(|o| o.what == opening.what && o.until == opening.until)
        }) {
            return Ok(false);
        }
        let Some(inner) = &self.inner else {
            return Ok(false);
        };
        match opening.until {
            Until::Once | Until::Thread => {
                if let Some(mut state) = self.state() {
                    let same = |o: &Opening| o.what == opening.what && o.until == opening.until;
                    state.openings.retain(|known| !same(known));
                }
            }
            Until::Project | Until::Always => {
                let capy = inner.facts.capy.first().ok_or("there is no sandbox here")?;
                let project = inner.project.as_ref().map(|project| project.key.as_path());
                let project = project.filter(|_| opening.until == Until::Project);
                // As the user wrote it
                let settings = Settings::load(capy);
                let entries = match opening.until {
                    Until::Project => &settings.project,
                    _ => &settings.always,
                };
                for entry in entries {
                    let what = self.stored(entry, &settings);
                    if what.is_some_and(|what| what.text() == opening.what) {
                        settings::close(capy, project, &entry.what).map_err(|e| {
                            format!("couldn't write {}: {e}", self.shown(&settings::file(capy)))
                        })?;
                    }
                }
            }
        }
        Ok(true)
    }

    /// The reply is over. Says whether something was closed
    pub fn end_turn(&self) -> bool {
        self.state().is_some_and(|mut state| {
            let before = state.openings.len();
            state
                .openings
                .retain(|opening| opening.until != Until::Once);
            std::mem::take(&mut state.off_once) || state.openings.len() < before
        })
    }

    /// Switch it on or off in this thread. None: as `sandbox.toml` says
    pub fn set(&self, on: Option<bool>) {
        if let Some(mut state) = self.state() {
            state.on = on;
        }
    }

    /// For the turn that is about to start
    pub fn set_off_once(&self) {
        if let Some(mut state) = self.state() {
            state.off_once = true;
        }
    }

    pub fn set_in_thread(&self) -> Option<bool> {
        self.state()?.on
    }

    /// What a command that the user approves for this reason gets besides
    pub fn for_approval(&self, reason: &str) -> Vec<Opening> {
        if !self.is_on() {
            return Vec::new();
        }
        let set = |name: &str| std::env::var_os(name).is_some();
        let needed = groups::for_approval(reason).iter().filter_map(|&name| {
            if name == Group::Tools.name() {
                return Some(What::Group(Group::Tools));
            }
            let what = self.parse(name).ok()?;
            let there = match &what {
                What::Path(path) => path.exists(),
                What::Variable(name) => set(name),
                What::Group(_) => true,
            };
            (there && !self.is_open(&what, false)).then_some(what)
        });
        let opening = |what: What| Opening {
            what: what.text(),
            write: false,
            until: Until::Once,
        };
        needed.map(opening).collect()
    }

    /// The rules as they are now
    pub fn plan(&self) -> Plan {
        let settings = self.settings();
        let mode = self.mode(&settings);
        let Some(inner) = self.inner.as_ref().filter(|_| mode != Mode::Off) else {
            return Plan::none();
        };
        let (mut openings, temp) = match self.state() {
            Some(state) => (state.openings.clone(), state.temp.clone()),
            None => return Plan::none(),
        };
        openings.extend(self.lasting(&settings));
        openings.extend(self.extra.iter().cloned());
        let temp = temp.filter(|dir| mode == Mode::Full && files::own_folder(dir));
        Plan::new(inner, mode, &openings, temp, self.ask)
    }

    /// A command of capy's own that looks at the project, such as `git status`: `.git/config` can name programs that it
    /// starts
    pub fn quiet_command(cwd: &Path, program: &str) -> std::process::Command {
        let plain = || std::process::Command::new(program);
        // Where nothing is closed, nothing has to be found out
        if !cfg!(target_os = "macos") || macos::works().is_err() {
            return plain();
        }
        let Some(home) = crate::paths::Home::from_env() else {
            return plain();
        };
        let sandbox = Self::new(cwd, Facts::from_env(&home, Vec::new()));
        let Some(profile) = sandbox.plan().profile() else {
            return plain();
        };
        let mut command = std::process::Command::new(macos::PROGRAM);
        command.arg("-p").arg(profile).arg(program);
        command
    }
}

impl Drop for Inner {
    /// The thread's temporary folder goes if there is nothing in it
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some(temp) = &state.temp {
            let _ = std::fs::remove_dir(temp);
        }
    }
}

impl What {
    /// As it is stored and sent
    pub fn text(&self) -> String {
        match self {
            Self::Path(path) => path.to_string_lossy().into_owned(),
            Self::Group(group) => group.name().to_string(),
            Self::Variable(name) => format!("${name}"),
        }
    }
}

pub fn tilde(path: &Path, home: Option<&Path>) -> String {
    let rest = home.and_then(|home| path.strip_prefix(home).ok());
    match rest {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    /// The file tools and the environment
    Rules,
    /// The system's sandbox too
    Full,
}

/// The rules for one call
#[derive(Debug, Clone)]
pub struct Plan {
    mode: Mode,
    rules: Vec<Rule>,
    keys: Vec<Keys>,
    sockets: Vec<PathBuf>,
    no_sockets: Vec<PathBuf>,
    pinned: Vec<PathBuf>,
    above: Vec<PathBuf>,
    groups: Vec<Group>,
    /// `gpgconf`, when commands may use gpg
    gpg: Option<PathBuf>,
    /// Names of variables that commands don't get
    pub hidden: Vec<String>,
    /// Commands' own `TMPDIR`
    temp: Option<PathBuf>,
    /// Folders for the project's files
    project: Vec<PathBuf>,
    temps: Vec<PathBuf>,
    cwd: PathBuf,
    home: Option<PathBuf>,
    ask: Ask,
}

/// A call wanted something that is closed
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Closed {
    /// As people write it
    pub shown: String,
    pub write: bool,
    pub why: Why,
    pub ask: Ask,
}

impl Plan {
    pub fn none() -> Self {
        Self {
            mode: Mode::Off,
            rules: Vec::new(),
            keys: Vec::new(),
            sockets: Vec::new(),
            no_sockets: Vec::new(),
            pinned: Vec::new(),
            above: Vec::new(),
            groups: Vec::new(),
            gpg: None,
            hidden: Vec::new(),
            temp: None,
            project: Vec::new(),
            temps: Vec::new(),
            cwd: PathBuf::from("."),
            home: None,
            ask: Ask::User,
        }
    }

    /// The path that `~/…` means
    pub fn under_home(&self, path: &str) -> Option<String> {
        let rest = path.strip_prefix('~')?;
        let home = self.home.as_ref()?.to_str()?;
        (rest.is_empty() || rest.starts_with('/')).then(|| format!("{home}{rest}"))
    }

    fn new(
        inner: &Inner,
        mode: Mode,
        openings: &[Opening],
        temp: Option<PathBuf>,
        ask: Ask,
    ) -> Self {
        let Inner {
            facts,
            places,
            project,
            ..
        } = inner;
        let project: Vec<PathBuf> = project
            .iter()
            .flat_map(Project::dirs)
            .map(Path::to_path_buf)
            .collect();
        let mut paths = Vec::new();
        let mut groups = Vec::new();
        let mut variables = Vec::new();
        for opening in openings {
            // Stored as text; a path is a real one already and must not be followed once more
            if let Some(name) = opening.what.strip_prefix('$') {
                variables.push(name.to_string());
            } else if opening.what.starts_with('/') {
                paths.push(Rule::open(&opening.what, opening.write));
            } else if let Some(group) = Group::find(&opening.what)
                .or((opening.what == Group::Tools.name()).then_some(Group::Tools))
            {
                groups.push(group);
                groups.extend(group.with());
            }
        }
        groups.sort_unstable();
        groups.dedup();

        let mut rules = places.first.clone();
        rules.extend(project.iter().map(|dir| Rule::open(dir, true)));
        rules.extend(paths.iter().cloned());
        let last = places::last(facts);
        // The user may let the model write skills, and may work on one
        let skills: Vec<&PathBuf> = last
            .iter()
            .filter(|r| r.read == Some(true))
            .map(|r| &r.path)
            .collect();
        let in_skills = |path: &Path| skills.iter().any(|dir| path.starts_with(dir));
        let mut again: Vec<Rule> = paths
            .iter()
            .filter(|r| in_skills(&r.path))
            .cloned()
            .collect();
        let own = project.iter().filter(|dir| in_skills(dir));
        again.extend(own.map(|dir| Rule::open(dir, true)));
        rules.extend(last);
        rules.extend(again);

        let holds_home = |dir: &Path| facts.homes.iter().any(|home| home.starts_with(dir));
        let mut sockets = project.clone();
        sockets.extend(temp.clone());
        let writable = paths.iter().filter(|r| r.write == Some(true));
        sockets.extend(
            writable
                .map(|r| r.path.clone())
                .filter(|path| !holds_home(path)),
        );
        let (mut keys, mut gpg) = (Vec::new(), None);
        for group in &groups {
            let opened: Opened = group.opens(facts, &places.installs);
            rules.extend(opened.rules);
            sockets.extend(opened.sockets);
            keys.extend(opened.keys);
            gpg = gpg.or(opened.starts);
        }

        let open = |name: &str| {
            variables.iter().any(|open| open == name)
                || groups.iter().any(|group| group.opens_variable(name))
        };
        let hidden = env::hidden(std::env::vars_os(), &facts.own_keys, open);

        // Moving a folder that something closed is in would take that to a place that is open
        let mut writable: Vec<&Path> = project
            .iter()
            .chain(&places.temps)
            .map(PathBuf::as_path)
            .collect();
        writable.extend(
            paths
                .iter()
                .filter(|r| r.write == Some(true))
                .map(|r| r.path.as_path()),
        );
        let mut pinned = places.roots.clone();
        for closed in facts.capy.iter().chain(&facts.homes) {
            let above = closed.ancestors().skip(1);
            let above = above.filter(|dir| writable.iter().any(|open| dir.starts_with(open)));
            pinned.extend(above.map(Path::to_path_buf));
        }
        pinned.sort_unstable();
        pinned.dedup();
        Self {
            mode,
            rules,
            keys,
            sockets,
            no_sockets: facts.capy.clone(),
            pinned,
            above: places.above.clone(),
            groups,
            gpg,
            hidden,
            temp,
            project,
            temps: places.temps.clone(),
            cwd: inner.cwd.clone(),
            home: facts.homes.first().cloned(),
            ask,
        }
    }

    /// The file tools follow the rules
    pub fn has_rules(&self) -> bool {
        self.mode != Mode::Off
    }

    /// Commands do too
    pub fn is_on(&self) -> bool {
        self.mode == Mode::Full
    }

    /// Whether this real path is open
    pub fn decide(&self, path: &Path, write: bool) -> Result<(), Why> {
        if !self.has_rules() {
            return Ok(());
        }
        // Terminals, disks, and `/dev/fd`: files that capy itself has open
        if let Ok(device) = path.strip_prefix("/dev") {
            let fine = match write {
                true => &["null"][..],
                false => &["null", "zero", "random", "urandom"],
            };
            return match fine.iter().any(|name| device == Path::new(name)) {
                true => Ok(()),
                false => Err(Why::Outside),
            };
        }
        decide(&self.rules, path, write)
    }

    /// Whether this path, as the model wrote it, is open. Returns the real one
    pub fn check(&self, path: &Path, write: bool) -> Result<PathBuf, Closed> {
        let path = self.cwd.join(path);
        // A link to nothing is what it is: the file tools don't write through it
        let real = real(&path).unwrap_or(path);
        self.decide(&real, write)
            .map(|()| real.clone())
            .map_err(|why| self.closed(&real, write, why))
    }

    fn closed(&self, path: &Path, write: bool, why: Why) -> Closed {
        // Not the file: the program that needs it has a name
        let group = match why {
            Why::Keys(group) if !self.groups.contains(&group) => Some(group),
            _ => None,
        };
        Closed {
            shown: match group {
                Some(group) => group.name().to_string(),
                None => tilde(path, self.home.as_deref()),
            },
            // Closed for reading as well is just closed
            write: write && group.is_none() && self.decide(path, false).is_ok(),
            why: if group.is_some() { Why::Outside } else { why },
            ask: self.ask,
        }
    }

    pub fn in_project(&self, path: &Path) -> bool {
        self.project.iter().any(|dir| path.starts_with(dir))
    }

    /// In a temporary folder, not one itself, and not in a project that is there
    pub fn is_temporary(&self, path: &Path) -> bool {
        self.temps
            .iter()
            .any(|dir| path.starts_with(dir) && path != dir)
            && !self.in_project(path)
            && !self.project.iter().any(|dir| dir.starts_with(path))
            && self.decide(path, true).is_ok()
    }

    /// The profile for the system's sandbox. None: commands run as they are
    pub fn profile(&self) -> Option<String> {
        self.is_on().then(|| {
            let profile = macos::Profile {
                rules: &self.rules,
                sockets: &self.sockets,
                no_sockets: &self.no_sockets,
                keys: &self.keys,
                pinned: &self.pinned,
                above: &self.above,
                groups: &self.groups,
            };
            profile.text()
        })
    }

    /// Before a command that may sign: start gpg's agent if it doesn't run. It holds the keys, and outside the sandbox
    /// it can read them. A moment when it is there already
    pub fn prepare(&self) {
        let Some(gpgconf) = self.gpg.as_ref().filter(|_| self.is_on()) else {
            return;
        };
        let mut launch = std::process::Command::new(gpgconf);
        launch.args(["--launch", "gpg-agent"]).stdin(Stdio::null());
        if let Err(e) = launch.output() {
            tracing::warn!("couldn't start gpg-agent: {e}");
        }
    }

    /// `bash -c command`, in the sandbox if there is one
    pub fn bash(&self, command: &str) -> tokio::process::Command {
        let mut bash = match self.profile() {
            Some(profile) => {
                let mut bash = tokio::process::Command::new(macos::PROGRAM);
                bash.arg("-p").arg(profile).arg("bash");
                bash
            }
            None => tokio::process::Command::new("bash"),
        };
        bash.arg("-c").arg(command);
        for name in &self.hidden {
            bash.env_remove(name);
        }
        if let Some(temp) = &self.temp {
            bash.env("TMPDIR", OsString::from(temp));
        }
        bash
    }
}

/// The folders that belong to the project
impl Project {
    pub fn dirs(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.root.as_path()).chain(self.git.as_deref())
    }
}

#[cfg(test)]
mod tests;
