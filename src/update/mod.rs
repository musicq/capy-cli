//! Self-update: check for a new release, verify it, install it next to the running one, roll back.
//! Sections 6.3 and 7 of docs/design/daemon.md.
//!
//! - check.rs: the machine-wide check (one GET of `latest.json` and its signature, at most every 6 hours)
//! - manifest.rs: what a release manifest is and every rule it must pass
//! - install.rs: `~/.capy/versions/<v>/capy`, the atomic `current` flip, rollback, clean-up, `--install-self`
//! - keys.rs: the release public keys compiled in
//!
//! Nothing here replaces a file that may be running: a version directory is complete before it is renamed into
//! place and is never written again, and "switching" is one `rename` of the `current` symlink.
//!
//! Only installs under `~/.capy/versions/` are updated. Homebrew, cargo, npm and other installs are only told
//! how to update; development builds don't check in the background at all.

mod check;
mod install;
mod keys;
mod manifest;

use std::io::{self, IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Args;
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::config_file::{self, ConfigFile, Mistake, Problem};
pub use check::Outcome;
use manifest::Release;

/// Where releases come from. `CAPY_UPDATE_URL` replaces it (mirrors, tests); the signature is still required
pub const DEFAULT_BASE_URL: &str = "https://github.com/musicq/capy-cli/releases";
const DEFAULT_INTERVAL_HOURS: u64 = 6;

/// The target triple of the release archive that fits this build. Linux uses the static musl build whatever
/// libc this binary was built against
pub const TARGET: Option<&str> = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("aarch64-apple-darwin")
} else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
    Some("x86_64-apple-darwin")
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("x86_64-unknown-linux-musl")
} else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
    Some("aarch64-unknown-linux-musl")
} else {
    None
};

/// `capy update`
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
#[group(multiple = false)]
pub struct UpdateArgs {
    /// Only check for a new version and say what `capy update` would do
    #[arg(long)]
    pub check: bool,
    /// Switch back to the version installed before the current one
    #[arg(long)]
    pub rollback: bool,
    /// Show the installed versions and the last check
    #[arg(long)]
    pub status: bool,
    /// Install this executable into ~/.capy (used by install.sh)
    #[arg(long, hide = true)]
    pub install_self: bool,
}

// ---------------------------------------------------------------------------------------------------------------
// Settings

/// `[update] mode`
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Download and stage new versions in the background; the next start uses them
    #[default]
    Auto,
    /// Only say that a new version exists
    Notify,
    /// No background checks. `capy update` still works
    Off,
}

/// The `[update]` table of config.toml
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub mode: Mode,
    pub check_interval: Duration,
    /// Stay on (or go to) exactly this version
    pub pin: Option<Version>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::Auto,
            check_interval: Duration::from_secs(DEFAULT_INTERVAL_HOURS * 3600),
            pin: None,
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct RawSettings {
    mode: Option<Mode>,
    check_interval_hours: Option<u64>,
    pin: Option<String>,
}

/// Everything else in the file belongs to other modules
#[derive(Deserialize, Default)]
#[serde(default)]
struct Wanted {
    update: RawSettings,
}

impl Settings {
    /// `[update]` of the config file, and what is wrong with it. With a mistake in it nothing is updated in the
    /// background: the wrong value may have been the one that forbids it. `capy update` still works
    pub fn read(file: &ConfigFile) -> (Self, Vec<Problem>) {
        let mut settings = Self::default();
        let raw = match file.read::<Wanted>() {
            Ok(wanted) => wanted.update,
            Err(problem) => return (Self::unknown(), vec![problem]),
        };
        let mut problems = Vec::new();
        let mut wrong = |setting: &str, message: String| {
            let mistake = Mistake::new(&[&["update", setting]], message);
            problems.push(file.locate(mistake));
        };
        match raw.check_interval_hours {
            Some(0) => wrong(
                "check_interval_hours",
                "[update] check_interval_hours must be at least 1".into(),
            ),
            Some(hours) => {
                settings.check_interval = Duration::from_secs(hours.min(24 * 365) * 3600)
            }
            None => {}
        }
        if let Some(pin) = raw.pin {
            match Version::parse(pin.trim().trim_start_matches('v')) {
                Ok(version) => settings.pin = Some(version),
                Err(_) => wrong("pin", "[update] pin has to be a version like 1.2.3".into()),
            }
        }
        settings.mode = match problems.is_empty() {
            true => raw.mode.unwrap_or_default(),
            false => Mode::Off,
        };
        (settings, problems)
    }

    /// What counts when the file doesn't say it
    fn unknown() -> Self {
        Self {
            mode: Mode::Off,
            ..Self::default()
        }
    }

    fn parse(text: &str) -> (Self, Vec<Problem>) {
        match ConfigFile::parse(text) {
            Ok(file) => Self::read(&file),
            Err(problem) => (Self::unknown(), vec![problem]),
        }
    }

    fn load(home: &Path) -> (Self, Option<String>) {
        let path = home.join("config.toml");
        let (settings, problems) = match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (Self::default(), None),
            Err(e) => (Self::unknown(), vec![Problem::unreadable(&e)]),
        };
        let path = config_file::shown_path(Some(&path));
        let problems: Vec<String> = problems.iter().map(|p| p.in_file(&path)).collect();
        let warning = (!problems.is_empty()).then(|| problems.join("; "));
        (settings, warning)
    }
}

/// The environment variables of section 7.6 that concern updates
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvSettings {
    /// `CAPY_NO_UPDATE` set to anything but empty or `0`: no network at all, not even `capy update`
    pub no_update: bool,
    /// `CI` set: no background checks (an explicit `capy update` still runs)
    pub ci: bool,
    /// `CAPY_UPDATE_URL`
    pub base_url: Option<String>,
}

impl EnvSettings {
    pub fn from_env() -> Self {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Self {
        let set = |name: &str| var(name).is_some_and(|v| !v.is_empty() && v != "0" && v != "false");
        Self {
            no_update: set("CAPY_NO_UPDATE"),
            ci: set("CI"),
            base_url: var("CAPY_UPDATE_URL").filter(|v| !v.trim().is_empty()),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Where we are

/// `~/.capy`, or `$CAPY_HOME`
pub fn home() -> Option<PathBuf> {
    crate::paths::Home::from_env().map(|home| home.root().to_path_buf())
}

/// How this executable was installed, which decides whether capy may replace it (section 6.3)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallKind {
    /// `~/.capy/versions/<v>/capy`: capy installs updates itself
    Managed,
    /// Under a `target/` directory of a cargo project, or a debug build: never checks on its own
    Dev,
    Homebrew,
    Cargo,
    Npm,
    /// Somewhere else, e.g. copied by hand
    Other,
}

impl InstallKind {
    /// Decide from the executable's real path (symlinks resolved)
    pub fn detect(exe: &Path, home: &Path, debug_build: bool) -> Self {
        let versions = home.join("versions");
        let real = versions.canonicalize().unwrap_or_else(|_| versions.clone());
        let parent = exe.parent().and_then(Path::parent);
        if (parent == Some(versions.as_path()) || parent == Some(real.as_path()))
            && exe.file_name().is_some_and(|name| name == "capy")
        {
            return Self::Managed;
        }
        if debug_build || in_cargo_target(exe) {
            return Self::Dev;
        }
        let text = exe.to_string_lossy();
        if text.contains("/Cellar/") || text.contains("/homebrew/") || text.contains("/.linuxbrew/")
        {
            return Self::Homebrew;
        }
        if text.contains("/node_modules/") {
            return Self::Npm;
        }
        if text.contains("/.cargo/bin/")
            || std::env::var_os("CARGO_HOME")
                .is_some_and(|cargo| exe.starts_with(Path::new(&cargo).join("bin")))
        {
            return Self::Cargo;
        }
        Self::Other
    }

    /// What to tell the user instead of installing
    pub fn hint(&self) -> &'static str {
        match self {
            Self::Managed => "run `capy update`",
            Self::Dev => "this is a development build; rebuild it",
            Self::Homebrew => "brew upgrade capy",
            Self::Cargo => "cargo install --locked --git https://github.com/musicq/capy-cli",
            Self::Npm => "update it with npm",
            Self::Other => {
                "update it the way you installed it, or reinstall with https://github.com/musicq/capy-cli/releases/latest/download/install.sh"
            }
        }
    }
}

/// `…/target/<profile>/capy` (or `…/target/<triple>/<profile>/capy`) inside a directory with a Cargo.toml
fn in_cargo_target(exe: &Path) -> bool {
    exe.ancestors().skip(1).take(3).any(|dir| {
        dir.file_name().is_some_and(|n| n == "target") && dir.with_file_name("Cargo.toml").is_file()
    })
}

/// Everything the update code needs to know about this machine. Built from the environment by `Context::new`;
/// tests build one by hand around a temporary directory and a test key
pub struct Context {
    pub home: PathBuf,
    /// `…/releases`, no trailing slash
    pub base_url: String,
    pub keys: Vec<minisign_verify::PublicKey>,
    pub running: Version,
    /// This executable's real path
    pub exe: Option<PathBuf>,
    pub kind: InstallKind,
    pub target: Option<&'static str>,
    pub settings: Settings,
    pub env: EnvSettings,
    /// `[update]` problems, shown once
    pub warning: Option<String>,
    /// Where `--install-self` puts the `capy` link
    pub bin_dir: Option<PathBuf>,
}

impl Context {
    /// None without a home directory
    pub fn new() -> Option<Self> {
        let home = home()?;
        let env = EnvSettings::from_env();
        let (settings, warning) = Settings::load(&home);
        let exe = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.canonicalize().ok());
        let kind = exe.as_deref().map_or(InstallKind::Other, |exe| {
            InstallKind::detect(exe, &home, cfg!(debug_assertions))
        });
        let bin_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".local/bin"));
        Some(Self {
            base_url: env
                .base_url
                .clone()
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
                .trim_end_matches('/')
                .to_string(),
            keys: keys::release_keys(),
            running: running_version(),
            exe,
            kind,
            target: TARGET,
            settings,
            env,
            warning,
            bin_dir,
            home,
        })
    }

    /// The manifest of the newest release, or of one version (a pin)
    fn manifest_url(&self, version: Option<&Version>) -> String {
        match version {
            None => format!("{}/latest/download/latest.json", self.base_url),
            Some(v) => format!("{}/download/v{v}/latest.json", self.base_url),
        }
    }

    /// Every asset URL in a manifest must start with this
    fn url_prefix(&self) -> String {
        format!("{}/download/", self.base_url)
    }

    /// Whether a background check may run at all (it may still not be due)
    pub fn background_allowed(&self) -> bool {
        !self.env.no_update
            && !self.env.ci
            && self.settings.mode != Mode::Off
            && self.kind != InstallKind::Dev
            && self.target.is_some()
    }
}

pub fn running_version() -> Version {
    Version::parse(crate::proto::VERSION).expect("capy's version is semver")
}

// ---------------------------------------------------------------------------------------------------------------
// update.json

/// The update check cache and install state, shared by every capy on the machine. Written whole to a temporary
/// file and renamed, under update.lock. Unknown fields are dropped; missing ones default
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// Unix seconds of the last check, successful or not
    pub last_check: Option<u64>,
    /// The newest version a verified manifest offered
    pub latest: Option<Version>,
    /// What `current` was flipped to by capy
    pub installed: Option<Version>,
    /// What `current` pointed to before, for rollback
    pub previous: Option<Version>,
    /// The highest version any verified manifest offered: an older manifest after it is a replay
    pub highest_seen: Option<Version>,
    /// Versions rolled back from; a newer release clears them
    pub skip: Vec<Version>,
    /// Versions whose daemon failed to start twice (see [`start_failed`])
    pub bad: Vec<Version>,
    /// Versions whose daemon failed to start once. The next time makes them bad, a start that works clears them
    pub suspect: Vec<Version>,
    pub last_error: Option<String>,
}

impl State {
    fn path(home: &Path) -> PathBuf {
        home.join("update.json")
    }

    pub fn load(home: &Path) -> Self {
        std::fs::read(Self::path(home))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, home: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        install::write_atomic(&Self::path(home), &bytes)
    }

    /// Whether a background check is due: none was made, by any capy on this machine, for `interval` seconds
    fn due(&self, interval: u64) -> bool {
        self.last_check
            .is_none_or(|last| now_secs().saturating_sub(last) >= interval)
    }

    /// When `update.json` last changed; None if it doesn't exist
    fn modified(home: &Path) -> Option<SystemTime> {
        std::fs::metadata(Self::path(home))
            .and_then(|meta| meta.modified())
            .ok()
    }

    /// Remember a verified manifest's version
    fn saw(&mut self, version: &Version) {
        if self.highest_seen.as_ref().is_none_or(|seen| version > seen) {
            self.highest_seen = Some(version.clone());
        }
        if self.latest.as_ref().is_none_or(|latest| version > latest) {
            self.latest = Some(version.clone());
        }
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// ---------------------------------------------------------------------------------------------------------------
// The TUI hook

/// How often an open TUI looks at `update.json` for another process's work, and whether a check is due
const WATCH_INTERVAL: Duration = Duration::from_secs(60);

/// What the TUI should show about updates
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// `current` points at this version, which isn't the one running: restarting switches to it
    Staged(Version),
    /// Nothing to restart into; one line that says what the user can do
    Hint(String),
}

/// Follow updates for as long as the TUI is open: a check at start and whenever one is due (at most one network
/// request per interval per machine), and a look at `update.json` once a minute to notice what another capy
/// staged. The receiver gets what there is to show each time that changes, starting with the first round's
/// answer; None means nothing (any more). No watcher at all when updates are off, in CI or for development builds
pub fn spawn_watcher(
    ctx: Arc<Context>,
    runtime: &tokio::runtime::Handle,
) -> Option<mpsc::Receiver<Option<Notice>>> {
    if !ctx.background_allowed() {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    runtime.spawn(watch(ctx, tx, WATCH_INTERVAL));
    Some(rx)
}

/// The watcher's loop. Ends when the receiver is gone
pub(crate) async fn watch(ctx: Arc<Context>, tx: mpsc::Sender<Option<Notice>>, every: Duration) {
    // When this process last ran a round of its own. update.json normally says when a check is due, but if it
    // can't be written, every minute would look due
    let mut last_round: Option<u64> = None;
    let mut seen = None;
    let mut said = None;
    loop {
        // Read before looking, so a change made meanwhile is noticed next time
        let modified = State::modified(&ctx.home);
        let interval = ctx.settings.check_interval.as_secs();
        let round = match last_round {
            None => true,
            Some(last) => {
                now_secs().saturating_sub(last) >= interval && State::load(&ctx.home).due(interval)
            }
        };
        let notice = if round {
            last_round = Some(now_secs());
            Some(background(&ctx).await)
        } else if modified != seen {
            Some(glance(&ctx))
        } else {
            None
        };
        seen = modified;
        if let Some(notice) = notice
            && said.as_ref() != Some(&notice)
        {
            if tx.send(notice.clone()).is_err() {
                return;
            }
            said = Some(notice);
        }
        tokio::time::sleep(every).await;
    }
}

/// One background round: check if due, stage in `auto` mode, and say what the user should know
pub async fn background(ctx: &Context) -> Option<Notice> {
    let mut release = None;
    if State::load(&ctx.home).due(ctx.settings.check_interval.as_secs())
        && let Ok(Outcome::Available(found)) = check::check(ctx, false).await
    {
        release = Some(found);
    }
    if ctx.kind == InstallKind::Managed
        && ctx.settings.mode == Mode::Auto
        && let Some(release) = &release
        && install::current_version(&ctx.home).as_ref() != Some(&release.version)
    {
        // A failure is recorded in update.json, and the user is told to run `capy update`, which shows it
        let _ = install::install(ctx, release).await;
    }
    if let Some(version) = staged(ctx) {
        return Some(Notice::Staged(version));
    }
    available(ctx, release.map(|release| release.version))
}

/// What another capy's change to `update.json` means here, without any network. In `auto` mode a version that is
/// known but not staged is no news: whoever found it is installing it right now
fn glance(ctx: &Context) -> Option<Notice> {
    if let Some(version) = staged(ctx) {
        return Some(Notice::Staged(version));
    }
    if ctx.kind == InstallKind::Managed && ctx.settings.mode == Mode::Auto {
        return None;
    }
    available(ctx, None)
}

/// What `~/.capy/current` points at: its version and the real path of its executable
pub fn current(home: &Path) -> Option<(Version, PathBuf)> {
    let version = install::current_version(home)?;
    let exe = install::exe(home, &version);
    exe.is_file().then_some((version, exe))
}

/// A version the user rolled back from, or one that is known not to work: nothing moves to it on its own
pub fn is_avoided(home: &Path, version: &Version) -> bool {
    let state = State::load(home);
    state.skip.contains(version) || state.bad.contains(version)
}

/// The installed version (`<home>/versions/<v>/capy`) that this real path is
pub fn version_at(home: &Path, exe: &Path) -> Option<Version> {
    if InstallKind::detect(exe, home, false) != InstallKind::Managed {
        return None;
    }
    let version = exe.parent()?.file_name()?.to_str()?;
    Version::parse(version).ok()
}

/// A daemon of this version died while it started. The second time in a row the version is bad: nothing moves to it on
/// its own any more, and capy offers the way back ([`way_back`])
pub fn start_failed(home: &Path, version: &Version) {
    change(home, |state| {
        if state.bad.contains(version) {
            return false;
        }
        if state.suspect.contains(version) {
            state.suspect.retain(|v| v != version);
            state.bad.push(version.clone());
        } else {
            state.suspect.push(version.clone());
        }
        true
    });
}

/// A daemon of this version runs: whatever was wrong with it is over
pub fn started(home: &Path, version: &Version) {
    let known = |state: &State| state.suspect.contains(version) || state.bad.contains(version);
    // Almost always nothing to do, so look first
    if known(&State::load(home)) {
        change(home, |state| {
            let was = known(state);
            state.suspect.retain(|v| v != version);
            state.bad.retain(|v| v != version);
            was
        });
    }
}

/// What to tell the user when new processes get a version that can't start daemons
pub fn way_back(home: &Path) -> Option<String> {
    let version = install::current_version(home)?;
    State::load(home).bad.contains(&version).then(|| {
        format!(
            "The background process of capy {version} doesn't start. Go back to the version before it: capy update --rollback"
        )
    })
}

/// Edit update.json if nobody else is at it for long. Losing such a note is no harm: it comes up again
fn change(home: &Path, edit: impl FnOnce(&mut State) -> bool) {
    let Some(_lock) = install::try_lock_for(home, Duration::from_secs(1)) else {
        return;
    };
    let mut state = State::load(home);
    if edit(&mut state) {
        let _ = state.save(home);
    }
}

/// The version a restart would switch to: what `current` points at, when that is newer than the running one (or
/// the pinned one). After a rollback `current` is older, and there is nothing to offer. Only managed installs:
/// the others don't start through `current`
pub fn staged(ctx: &Context) -> Option<Version> {
    if ctx.kind != InstallKind::Managed {
        return None;
    }
    let current = install::current_version(&ctx.home)?;
    let wanted = current > ctx.running
        || (current != ctx.running && ctx.settings.pin.as_ref() == Some(&current));
    let usable = wanted
        && ctx.home.join("current/capy").is_file()
        && !State::load(&ctx.home).bad.contains(&current);
    usable.then_some(current)
}

/// The line about a newer version that isn't staged. `found`: what this round's check offered; without one, the
/// last answer anyone on this machine got
fn available(ctx: &Context, found: Option<Version>) -> Option<Notice> {
    let version = match found {
        Some(version) => version,
        None if ctx.settings.pin.is_some() => return None,
        None => {
            let state = State::load(&ctx.home);
            let latest = state.latest?;
            if latest <= ctx.running || state.skip.contains(&latest) || state.bad.contains(&latest)
            {
                return None;
            }
            latest
        }
    };
    Some(Notice::Hint(if ctx.kind == InstallKind::Managed {
        format!("capy {version} is available — run `capy update`")
    } else {
        format!("capy {version} is available: {}", ctx.kind.hint())
    }))
}

/// Make sure the staged version starts before giving up the terminal for it: run `<home>/current/capy --version`.
/// Returns that path, the one to exec
pub fn preflight(ctx: &Context, version: &Version) -> anyhow::Result<PathBuf> {
    let exe = ctx.home.join("current/capy");
    install::probe(&exe, version)?;
    Ok(exe)
}

// ---------------------------------------------------------------------------------------------------------------
// `capy update`

/// Run `capy update [--check | --rollback | --status]`
pub fn command(args: &UpdateArgs) -> ExitCode {
    let Some(ctx) = Context::new() else {
        eprintln!("capy: no home directory (set HOME or CAPY_HOME)");
        return ExitCode::FAILURE;
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("capy: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut out = io::stdout();
    match runtime.block_on(run_command(&ctx, args, &mut out)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = out.flush();
            eprintln!("capy: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run_command(
    ctx: &Context,
    args: &UpdateArgs,
    out: &mut dyn io::Write,
) -> anyhow::Result<()> {
    if let Some(warning) = &ctx.warning {
        writeln!(out, "⚠ {warning}")?;
    }
    if args.status {
        return status(ctx, out);
    }
    if args.install_self {
        let report = install::install_self(ctx)?;
        writeln!(
            out,
            "Installed capy {} to {}",
            ctx.running,
            report.exe.display()
        )?;
        if let Some(link) = &report.link {
            writeln!(
                out,
                "Linked {} → {}",
                link.display(),
                ctx.home.join("current/capy").display()
            )?;
        }
        for note in &report.notes {
            writeln!(out, "{note}")?;
        }
        return Ok(());
    }
    if args.rollback {
        let (from, to) = install::rollback(ctx)?;
        writeln!(
            out,
            "Switched from capy {from} back to {to}. {from} will be skipped until a newer release."
        )?;
        writeln!(
            out,
            "Open capy windows keep their version until they restart."
        )?;
        tell_daemons(ctx, &from, &to, out).await?;
        return Ok(());
    }
    if ctx.env.no_update {
        anyhow::bail!("updates are disabled by CAPY_NO_UPDATE");
    }
    let spinner = io::stderr().is_terminal();
    if spinner {
        eprint!("Checking for a new version of capy…\r");
    }
    let outcome = check::check(ctx, true).await;
    if spinner {
        eprint!("\x1b[2K");
    }
    let release = match outcome? {
        Outcome::UpToDate => {
            writeln!(out, "capy {} is up to date.", ctx.running)?;
            return Ok(());
        }
        Outcome::Held(why) => {
            writeln!(out, "capy {} stays: {why}.", ctx.running)?;
            return Ok(());
        }
        Outcome::NoInfo(why) => anyhow::bail!("couldn't check for updates: {why}"),
        Outcome::Available(release) => release,
    };
    if args.check || ctx.kind != InstallKind::Managed {
        describe(ctx, &release, out)?;
        return Ok(());
    }
    if install::current_version(&ctx.home).as_ref() == Some(&release.version) {
        writeln!(
            out,
            "capy {} is already installed. Restart capy to use it.",
            release.version
        )?;
        return Ok(());
    }
    writeln!(out, "Downloading capy {}…", release.version)?;
    let version = install::install(ctx, &release).await?;
    writeln!(
        out,
        "Installed capy {version}. New capy processes use it; running ones keep {}.",
        ctx.running
    )?;
    Ok(())
}

/// After a rollback: the background processes on the abandoned version switch back too, each when its thread is idle
async fn tell_daemons(
    ctx: &Context,
    from: &Version,
    to: &Version,
    out: &mut dyn io::Write,
) -> io::Result<()> {
    let home = crate::paths::Home::new(&ctx.home);
    let exe = install::exe(&ctx.home, to);
    let answers = crate::daemon::upgrade::ask_all(&home, from, &exe).await;
    let told = answers.iter().filter(|(_, answer)| answer.is_ok()).count();
    if told > 0 {
        let threads = if told == 1 { "thread" } else { "threads" };
        writeln!(
            out,
            "The background process of {told} {threads} switches back to {to} once idle."
        )?;
    }
    for (id, answer) in &answers {
        if let Err(problem) = answer {
            writeln!(
                out,
                "⚠ The background process of thread {} stays on {from}: {problem}",
                id.short()
            )?;
        }
    }
    Ok(())
}

fn describe(ctx: &Context, release: &Release, out: &mut dyn io::Write) -> io::Result<()> {
    let direction = if release.version > ctx.running {
        "available"
    } else {
        "pinned"
    };
    writeln!(
        out,
        "capy {} is {direction} (running {}).",
        release.version, ctx.running
    )?;
    if let Some(notes) = &release.notes {
        writeln!(out, "Release notes: {notes}")?;
    }
    if ctx.kind == InstallKind::Managed {
        writeln!(out, "Install it with `capy update`.")
    } else {
        writeln!(
            out,
            "This capy isn't installed by capy's installer, so it won't update itself: {}",
            ctx.kind.hint()
        )
    }
}

fn status(ctx: &Context, out: &mut dyn io::Write) -> anyhow::Result<()> {
    let state = State::load(&ctx.home);
    let show = |v: &Option<Version>| {
        v.as_ref()
            .map_or_else(|| "-".to_string(), Version::to_string)
    };
    writeln!(
        out,
        "running:   {} ({:?} install{})",
        ctx.running,
        ctx.kind,
        ctx.exe
            .as_ref()
            .map(|e| format!(", {}", e.display()))
            .unwrap_or_default()
    )?;
    writeln!(
        out,
        "current:   {}",
        show(&install::current_version(&ctx.home))
    )?;
    writeln!(out, "previous:  {}", show(&state.previous))?;
    writeln!(
        out,
        "installed: {}",
        match install::installed_versions(&ctx.home).as_slice() {
            [] => "-".to_string(),
            versions => versions
                .iter()
                .map(Version::to_string)
                .collect::<Vec<_>>()
                .join(", "),
        }
    )?;
    writeln!(out, "latest:    {}", show(&state.latest))?;
    let mode = if ctx.env.no_update {
        "off (CAPY_NO_UPDATE)".to_string()
    } else {
        format!("{:?}", ctx.settings.mode).to_lowercase()
    };
    writeln!(
        out,
        "mode:      {mode}{}",
        ctx.settings
            .pin
            .as_ref()
            .map(|p| format!(", pinned to {p}"))
            .unwrap_or_default()
    )?;
    let last = state.last_check.map_or_else(
        || "never".to_string(),
        |t| format!("{} min ago", now_secs().saturating_sub(t) / 60),
    );
    writeln!(out, "checked:   {last}")?;
    if !state.skip.is_empty() {
        writeln!(
            out,
            "skipped:   {}",
            state
                .skip
                .iter()
                .map(Version::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )?;
    }
    if !state.bad.is_empty() {
        let bad: Vec<String> = state.bad.iter().map(Version::to_string).collect();
        writeln!(
            out,
            "broken:    {} (the background process doesn't start)",
            bad.join(", ")
        )?;
    }
    if let Some(error) = &state.last_error {
        writeln!(out, "last error: {error}")?;
    }
    if ctx.keys.is_empty() {
        writeln!(
            out,
            "note:      this build has no release key, so it can't verify updates"
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------------
// Test support: a key pair, signing, a release archive, a local HTTP server

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::sync::Mutex;

    /// A throwaway minisign key pair, made fresh for each test. Ed25519: SLH-DSA signing is slow in debug builds
    pub struct TestKey {
        pair: minisign::KeyPair,
    }

    impl TestKey {
        pub fn new() -> Self {
            let pair =
                minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
                    .unwrap();
            Self { pair }
        }

        pub fn public_base64(&self) -> String {
            self.pair.pk.to_base64()
        }

        pub fn public(&self) -> minisign_verify::PublicKey {
            minisign_verify::PublicKey::from_base64(&self.public_base64()).unwrap()
        }

        pub fn sign(&self, body: &[u8]) -> String {
            minisign::sign(Some(&self.pair.pk), &self.pair.sk, body, Some("test"), None)
                .unwrap()
                .to_string()
        }
    }

    /// A gzip'd tar like dist makes: `capy-cli-<target>/capy`, here a script that prints `capy <version>`
    pub fn archive(target: &str, version: &str) -> Vec<u8> {
        archive_printing(target, &format!("capy {version}"))
    }

    pub fn archive_printing(target: &str, says: &str) -> Vec<u8> {
        let script = format!("#!/bin/sh\necho '{says}'\n");
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut add = |path: String, body: &[u8], mode| {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(mode);
            header.set_cksum();
            builder.append_data(&mut header, path, body).unwrap();
        };
        add(format!("capy-cli-{target}/README.md"), b"readme", 0o644);
        add(format!("capy-cli-{target}/capy"), script.as_bytes(), 0o755);
        builder.into_inner().unwrap().finish().unwrap()
    }

    pub fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::Digest;
        sha2::Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Serves fixed bodies by path over plain HTTP on 127.0.0.1, `404` for anything else.
    /// Counts requests so tests can see that a check was (or wasn't) made
    pub struct Server {
        pub base: String,
        files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
        pub hits: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        pub fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}/releases", listener.local_addr().unwrap());
            let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
            let hits: Arc<Mutex<Vec<String>>> = Arc::default();
            let (served, seen) = (files.clone(), hits.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request = String::new();
                    if reader.read_line(&mut request).is_err() {
                        continue;
                    }
                    // Drain the headers
                    let mut line = String::new();
                    while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                        line.clear();
                    }
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    seen.lock().unwrap().push(path.clone());
                    let body = served.lock().unwrap().get(&path).cloned();
                    let response = match body {
                        Some(body) => {
                            let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
                            r.extend_from_slice(&body);
                            r
                        }
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                    };
                    let _ = std::io::Write::write_all(&mut stream, &response);
                    let _ = stream.read(&mut [0; 1]);
                }
            });
            Self { base, files, hits }
        }

        pub fn put(&self, path: &str, body: impl Into<Vec<u8>>) {
            self.files
                .lock()
                .unwrap()
                .insert(path.to_string(), body.into());
        }

        pub fn remove(&self, path: &str) {
            self.files.lock().unwrap().remove(path);
        }

        pub fn hits(&self) -> Vec<String> {
            self.hits.lock().unwrap().clone()
        }

        /// Publish a signed release: its archive and `latest.json` under both the version's and the latest URL
        pub fn publish(
            &self,
            key: &TestKey,
            target: &str,
            version: &str,
            archive: &[u8],
        ) -> manifest::Manifest {
            let file = format!("capy-cli-{target}.tar.gz");
            let path = format!("/releases/download/v{version}/{file}");
            self.put(&path, archive.to_vec());
            let mut assets = std::collections::BTreeMap::new();
            assets.insert(
                target.to_string(),
                manifest::Asset {
                    url: format!("{}/download/v{version}/{file}", self.base),
                    sha256: sha256_hex(archive),
                    size: archive.len() as u64,
                },
            );
            let manifest = manifest::Manifest {
                schema: 1,
                version: version.into(),
                published: None,
                notes: None,
                protocol: None,
                assets,
            };
            self.publish_manifest(key, version, &manifest);
            manifest
        }

        pub fn publish_manifest(
            &self,
            key: &TestKey,
            version: &str,
            manifest: &manifest::Manifest,
        ) {
            let body = serde_json::to_vec(manifest).unwrap();
            let signature = key.sign(&body);
            for dir in [
                "latest/download".to_string(),
                format!("download/v{version}"),
            ] {
                self.put(&format!("/releases/{dir}/latest.json"), body.clone());
                self.put(
                    &format!("/releases/{dir}/latest.json.minisig"),
                    signature.clone(),
                );
            }
        }
    }

    pub const TEST_TARGET: &str = "x86_64-unknown-linux-musl";

    /// A managed install of `running` in a temporary home, served by `server`, trusting `key`
    pub fn context(home: &Path, server: &Server, key: &TestKey, running: &str) -> Context {
        let exe = home.join("versions").join(running).join("capy");
        Context {
            home: home.to_path_buf(),
            base_url: server.base.clone(),
            keys: vec![key.public()],
            running: Version::parse(running).unwrap(),
            exe: Some(exe),
            kind: InstallKind::Managed,
            target: Some(TEST_TARGET),
            settings: Settings::default(),
            env: EnvSettings::default(),
            warning: None,
            bin_dir: Some(home.join("bin")),
        }
    }

    #[test]
    fn the_model_config_accepts_the_update_table() {
        // llm/config.rs denies unknown tables; [update] must not cost the user their model settings
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "model = 'deepseek/deepseek-flash'\n[update]\nmode = 'notify'\npin = '0.3.2'\n",
        )
        .unwrap();
        let registry = crate::llm::Registry::load(Some(&path));
        assert!(registry.warning.is_none(), "{:?}", registry.warning);
    }

    #[test]
    fn settings_parse_with_defaults_and_warnings() {
        assert_eq!(Settings::parse(""), (Settings::default(), Vec::new()));
        assert_eq!(
            Settings::parse("model = 'x'\n[mcp_servers.a]\ncommand = 'y'\n").0,
            Settings::default()
        );
        let (s, problems) = Settings::parse(
            "[update]\nmode = 'notify'\ncheck_interval_hours = 24\npin = 'v0.3.2'\n",
        );
        assert_eq!(problems, []);
        assert_eq!(s.mode, Mode::Notify);
        assert_eq!(s.check_interval, Duration::from_secs(24 * 3600));
        assert_eq!(s.pin, Some(Version::parse("0.3.2").unwrap()));
        // One capy doesn't know costs only itself
        let (s, problems) = Settings::parse("[update]\nmodes = 'auto'\nmode = 'off'\n");
        assert_eq!((s.mode, problems), (Mode::Off, Vec::new()));
    }

    #[test]
    fn a_mistake_in_the_file_turns_background_updates_off_and_is_said() {
        for (text, says) in [
            (
                "[update]\nmode = 'SECRET'\n",
                "config, line 2: update.mode has to be one of \"auto\", \"notify\", \"off\"",
            ),
            (
                "[update]\nmode = 'auto'\npin = 'SECRET'",
                "config, line 3: [update] pin has to be a version like 1.2.3",
            ),
            (
                "[update]\ncheck_interval_hours = 0",
                "config, line 2: [update] check_interval_hours must be at least 1",
            ),
            (
                "\n[update",
                "config, line 2: this isn't TOML: unclosed table, expected `]`",
            ),
        ] {
            let (settings, problems) = Settings::parse(text);
            assert_eq!(settings.mode, Mode::Off, "{text}");
            let said: Vec<String> = problems.iter().map(|p| p.in_file("config")).collect();
            assert_eq!(said, [says]);
            // The TUI and capy -p don't start with it
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            std::fs::write(&path, text).unwrap();
            let registry = crate::llm::Registry::load(Some(&path));
            let line = says.strip_prefix("config").unwrap();
            assert!(registry.problem().unwrap().ends_with(line));
        }
    }

    #[test]
    fn every_known_setting_is_read() {
        #[derive(Deserialize)]
        struct File {
            #[serde(rename = "update")]
            _update: RawSettings,
        }
        crate::config_file::tests::reads_all::<File>("update");
    }

    #[test]
    fn environment_switches() {
        let vars = |pairs: &'static [(&'static str, &'static str)]| {
            EnvSettings::from_vars(move |name| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.to_string())
            })
        };
        assert_eq!(vars(&[]), EnvSettings::default());
        assert!(vars(&[("CAPY_NO_UPDATE", "1")]).no_update);
        assert!(!vars(&[("CAPY_NO_UPDATE", "0")]).no_update);
        assert!(!vars(&[("CAPY_NO_UPDATE", "")]).no_update);
        assert!(vars(&[("CI", "true")]).ci);
        assert_eq!(
            vars(&[("CAPY_UPDATE_URL", "http://x/releases")])
                .base_url
                .as_deref(),
            Some("http://x/releases")
        );
    }

    #[test]
    fn background_checks_only_where_allowed() {
        let home = tempfile::tempdir().unwrap();
        let server = Server::start();
        let key = TestKey::new();
        let mut ctx = context(home.path(), &server, &key, "0.3.0");
        assert!(ctx.background_allowed());
        for change in [
            (|c: &mut Context| c.env.no_update = true) as fn(&mut Context),
            |c| c.env.ci = true,
            |c| c.settings.mode = Mode::Off,
            |c| c.kind = InstallKind::Dev,
            |c| c.target = None,
        ] {
            let mut changed = context(home.path(), &server, &key, "0.3.0");
            change(&mut changed);
            assert!(!changed.background_allowed());
        }
        ctx.settings.mode = Mode::Notify;
        assert!(ctx.background_allowed());
    }

    #[test]
    fn install_kinds() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(h.join("versions/0.4.0")).unwrap();
        let managed = h.join("versions/0.4.0/capy");
        let real_home = h.canonicalize().unwrap();
        assert_eq!(
            InstallKind::detect(&real_home.join("versions/0.4.0/capy"), h, false),
            InstallKind::Managed
        );
        assert_eq!(
            InstallKind::detect(&managed, h, false),
            InstallKind::Managed
        );
        // A debug build is a development build wherever it is
        assert_eq!(
            InstallKind::detect(&real_home.join("versions/0.4.0/capy"), h, true),
            InstallKind::Managed
        );
        assert_eq!(
            InstallKind::detect(Path::new("/usr/local/bin/capy"), h, true),
            InstallKind::Dev
        );

        // cargo build: target/release/capy next to a Cargo.toml
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("Cargo.toml"), "").unwrap();
        let built = project.path().join("target/release/capy");
        assert_eq!(InstallKind::detect(&built, h, false), InstallKind::Dev);
        let cross = project
            .path()
            .join("target/x86_64-unknown-linux-musl/dist/capy");
        assert_eq!(InstallKind::detect(&cross, h, false), InstallKind::Dev);
        // A `target` directory that isn't a cargo project's
        assert_eq!(
            InstallKind::detect(Path::new("/srv/target/capy"), h, false),
            InstallKind::Other
        );

        assert_eq!(
            InstallKind::detect(
                Path::new("/opt/homebrew/Cellar/capy/0.4.0/bin/capy"),
                h,
                false
            ),
            InstallKind::Homebrew
        );
        assert_eq!(
            InstallKind::detect(Path::new("/usr/local/Cellar/capy/0.4.0/bin/capy"), h, false),
            InstallKind::Homebrew
        );
        assert_eq!(
            InstallKind::detect(Path::new("/home/u/.linuxbrew/bin/capy"), h, false),
            InstallKind::Homebrew
        );
        assert_eq!(
            InstallKind::detect(Path::new("/Users/u/.cargo/bin/capy"), h, false),
            InstallKind::Cargo
        );
        assert_eq!(
            InstallKind::detect(
                Path::new("/usr/lib/node_modules/capy-cli-darwin-arm64/bin/capy"),
                h,
                false
            ),
            InstallKind::Npm
        );
        assert_eq!(
            InstallKind::detect(Path::new("/usr/local/bin/capy"), h, false),
            InstallKind::Other
        );
        // Not `versions/<v>/capy` exactly
        assert_eq!(
            InstallKind::detect(&real_home.join("versions/capy"), h, false),
            InstallKind::Other
        );
        assert_eq!(
            InstallKind::detect(&real_home.join("versions/0.4.0/bin/capy"), h, false),
            InstallKind::Other
        );
    }

    #[test]
    fn a_version_is_bad_after_two_failed_starts_in_a_row() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let [old, new] = ["0.4.0", "0.5.0"].map(|v| Version::parse(v).unwrap());
        stage(h, "0.5.0");
        assert_eq!(State::load(h).bad, []);
        start_failed(h, &new);
        assert_eq!(way_back(h), None);
        started(h, &new);
        start_failed(h, &new);
        start_failed(h, &old);
        assert!(!is_avoided(h, &new) && !is_avoided(h, &old));
        start_failed(h, &new);
        assert!(is_avoided(h, &new) && !is_avoided(h, &old));
        assert!(way_back(h).unwrap().contains("capy update --rollback"));
        assert_eq!(State::load(h).suspect, [old]);
        let exe = h.join("versions/0.5.0/capy");
        assert_eq!(version_at(h, &exe), Some(new));
        assert_eq!(version_at(h, Path::new("/usr/bin/capy")), None);
        // The updater is at work: the note is lost, and that's all
        // (a program that another test starts just now may still have the last one)
        let _lock = install::try_lock_for(h, Duration::from_secs(5)).unwrap();
        assert!(install::try_lock_for(h, Duration::ZERO).is_none());
    }

    #[test]
    fn state_round_trips_and_tolerates_junk() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(State::load(home.path()), State::default());
        let mut state = State {
            last_check: Some(5),
            skip: vec![Version::parse("0.4.0").unwrap()],
            ..State::default()
        };
        state.saw(&Version::parse("0.5.0").unwrap());
        state.saw(&Version::parse("0.4.5").unwrap());
        assert_eq!(state.highest_seen, Some(Version::parse("0.5.0").unwrap()));
        state.save(home.path()).unwrap();
        assert_eq!(State::load(home.path()), state);
        std::fs::write(
            home.path().join("update.json"),
            "{\"last_check\": 7, \"future\": 1}",
        )
        .unwrap();
        assert_eq!(State::load(home.path()).last_check, Some(7));
        std::fs::write(home.path().join("update.json"), "garbage").unwrap();
        assert_eq!(State::load(home.path()), State::default());
    }

    fn run(ctx: &Context, args: UpdateArgs) -> (anyhow::Result<()>, String) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut out = Vec::new();
        let result = runtime.block_on(run_command(ctx, &args, &mut out));
        (result, String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_update_command_end_to_end() {
        let home = tempfile::tempdir().unwrap();
        let server = Server::start();
        let key = TestKey::new();
        let ctx = context(home.path(), &server, &key, "0.3.0");

        // Nothing published yet: no information is an error for the explicit command
        let (result, _) = run(&ctx, UpdateArgs::default());
        assert!(result.unwrap_err().to_string().contains("couldn't check"));

        server.publish(&key, TEST_TARGET, "0.4.0", &archive(TEST_TARGET, "0.4.0"));
        let (result, out) = run(
            &ctx,
            UpdateArgs {
                check: true,
                ..UpdateArgs::default()
            },
        );
        result.unwrap();
        assert!(
            out.contains("capy 0.4.0 is available (running 0.3.0)"),
            "{out}"
        );
        assert!(
            !home.path().join("versions/0.4.0").exists(),
            "--check installs nothing"
        );

        let (result, out) = run(&ctx, UpdateArgs::default());
        result.unwrap();
        assert!(out.contains("Installed capy 0.4.0"), "{out}");
        assert_eq!(
            install::current_version(home.path()),
            Some(Version::parse("0.4.0").unwrap())
        );
        let (result, out) = run(&ctx, UpdateArgs::default());
        result.unwrap();
        assert!(out.contains("already installed"), "{out}");

        let (result, out) = run(
            &ctx,
            UpdateArgs {
                status: true,
                ..UpdateArgs::default()
            },
        );
        result.unwrap();
        assert!(
            out.contains("current:   0.4.0") && out.contains("latest:    0.4.0"),
            "{out}"
        );

        // An install capy doesn't manage is only told
        let mut brew = context(home.path(), &server, &key, "0.3.0");
        brew.kind = InstallKind::Homebrew;
        std::fs::remove_file(home.path().join("update.json")).unwrap();
        let (result, out) = run(&brew, UpdateArgs::default());
        result.unwrap();
        assert!(out.contains("brew upgrade capy"), "{out}");

        // CAPY_NO_UPDATE stops even the explicit command, before any request
        let before = server.hits().len();
        let mut off = context(home.path(), &server, &key, "0.3.0");
        off.env.no_update = true;
        assert!(
            run(&off, UpdateArgs::default())
                .0
                .unwrap_err()
                .to_string()
                .contains("CAPY_NO_UPDATE")
        );
        assert_eq!(server.hits().len(), before);
    }

    #[test]
    fn background_round_notifies_stages_and_respects_the_interval() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let home = tempfile::tempdir().unwrap();
        let server = Server::start();
        let key = TestKey::new();
        server.publish(&key, TEST_TARGET, "0.4.0", &archive(TEST_TARGET, "0.4.0"));

        // notify: says so, installs nothing
        let mut ctx = context(home.path(), &server, &key, "0.3.0");
        ctx.settings.mode = Mode::Notify;
        let hint = runtime.block_on(background(&ctx)).unwrap();
        assert_eq!(
            hint,
            Notice::Hint("capy 0.4.0 is available — run `capy update`".into())
        );
        assert!(install::current_version(home.path()).is_none());
        let checks = server.hits().len();
        // Not due again: no request, the cached answer is repeated
        assert_eq!(runtime.block_on(background(&ctx)).unwrap(), hint);
        assert_eq!(server.hits().len(), checks);

        // auto: stages it (after the interval)
        let mut state = State::load(home.path());
        state.last_check = Some(0);
        state.save(home.path()).unwrap();
        ctx.settings.mode = Mode::Auto;
        let staged_4 = Notice::Staged(Version::parse("0.4.0").unwrap());
        assert_eq!(runtime.block_on(background(&ctx)).unwrap(), staged_4);
        assert_eq!(
            install::current_version(home.path()),
            Some(Version::parse("0.4.0").unwrap())
        );

        // Unmanaged installs get the hint
        let mut cargo = context(home.path(), &server, &key, "0.3.0");
        cargo.kind = InstallKind::Cargo;
        assert_eq!(
            runtime.block_on(background(&cargo)).unwrap(),
            Notice::Hint("capy 0.4.0 is available: cargo install --locked --git https://github.com/musicq/capy-cli".into())
        );

        // The new version itself has nothing to say
        let new = context(home.path(), &server, &key, "0.4.0");
        assert_eq!(runtime.block_on(background(&new)), None);
    }
    /// What another capy leaves behind when it stages `version`: the version directory, `current`, update.json
    pub fn stage(home: &Path, version: &str) {
        let dir = home.join("versions").join(version);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("capy");
        std::fs::write(&exe, format!("#!/bin/sh\necho 'capy {version}'\n")).unwrap();
        std::fs::set_permissions(&exe, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        point_current(home, version);
    }

    pub fn point_current(home: &Path, version: &str) {
        let tmp = home.join(".current.test");
        std::os::unix::fs::symlink(Path::new("versions").join(version), &tmp).unwrap();
        std::fs::rename(&tmp, home.join("current")).unwrap();
        let version = Version::parse(version).unwrap();
        let mut state = State::load(home);
        state.last_check = Some(now_secs());
        state.installed = Some(version.clone());
        state.saw(&version);
        state.save(home).unwrap();
    }

    #[test]
    fn staged_is_what_current_points_at_when_it_is_newer_or_pinned() {
        let home = tempfile::tempdir().unwrap();
        let (server, key) = (Server::start(), TestKey::new());
        let v = |v: &str| Version::parse(v).unwrap();
        let mut ctx = context(home.path(), &server, &key, "0.3.0");
        assert_eq!(staged(&ctx), None);
        stage(home.path(), "0.3.0");
        assert_eq!(staged(&ctx), None);
        stage(home.path(), "0.4.0");
        assert_eq!(staged(&ctx), Some(v("0.4.0")));
        assert_eq!(
            preflight(&ctx, &v("0.4.0")).unwrap(),
            home.path().join("current/capy")
        );
        assert!(preflight(&ctx, &v("0.5.0")).is_err());
        // Rolled back below the running version: nothing to offer, unless it is pinned
        stage(home.path(), "0.2.0");
        assert_eq!(staged(&ctx), None);
        ctx.settings.pin = Some(v("0.2.0"));
        assert_eq!(staged(&ctx), Some(v("0.2.0")));
        // Installs capy doesn't manage don't start through `current`
        ctx.kind = InstallKind::Homebrew;
        assert_eq!(staged(&ctx), None);
    }

    #[test]
    fn the_watcher_picks_up_another_processs_staging() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let home = tempfile::tempdir().unwrap();
        let (server, key) = (Server::start(), TestKey::new());
        // Checked a moment ago: this process has no reason to go to the network
        State {
            last_check: Some(now_secs()),
            ..State::default()
        }
        .save(home.path())
        .unwrap();
        let ctx = Arc::new(context(home.path(), &server, &key, "0.3.0"));
        let (tx, rx) = mpsc::channel();
        let watcher = runtime.spawn(watch(ctx, tx, Duration::from_millis(5)));
        let next = || rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(next(), None);

        // Another capy found 0.4.0 and is still downloading it: nothing to say yet, `next` below skips no message
        let mut state = State::load(home.path());
        state.saw(&Version::parse("0.4.0").unwrap());
        state.save(home.path()).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        stage(home.path(), "0.4.0");
        assert_eq!(
            next(),
            Some(Notice::Staged(Version::parse("0.4.0").unwrap()))
        );
        // Rolled back elsewhere: the offer is withdrawn
        stage(home.path(), "0.3.0");
        assert_eq!(next(), None);
        assert_eq!(server.hits(), Vec::<String>::new());

        // It ends with the TUI
        drop(rx);
        stage(home.path(), "0.4.0");
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), watcher)
                .await
                .unwrap()
                .unwrap();
        });
    }

    #[test]
    fn the_watcher_checks_again_when_the_interval_is_over() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let home = tempfile::tempdir().unwrap();
        let (server, key) = (Server::start(), TestKey::new());
        let mut ctx = context(home.path(), &server, &key, "0.3.0");
        ctx.settings.check_interval = Duration::from_secs(1);
        let (tx, rx) = mpsc::channel();
        runtime.spawn(watch(Arc::new(ctx), tx, Duration::from_millis(5)));
        let next = || rx.recv_timeout(Duration::from_secs(20)).unwrap();
        // Nothing is published at start; a later check of the same process finds and stages the release
        assert_eq!(next(), None);
        server.publish(&key, TEST_TARGET, "0.4.0", &archive(TEST_TARGET, "0.4.0"));
        assert_eq!(
            next(),
            Some(Notice::Staged(Version::parse("0.4.0").unwrap()))
        );
    }

    #[test]
    fn an_unwritable_state_file_does_not_mean_a_request_a_minute() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let home = tempfile::tempdir().unwrap();
        let (server, key) = (Server::start(), TestKey::new());
        // A directory in its place: it can be neither read nor replaced
        std::fs::create_dir(home.path().join("update.json")).unwrap();
        let ctx = Arc::new(context(home.path(), &server, &key, "0.3.0"));
        let (tx, rx) = mpsc::channel();
        runtime.spawn(watch(ctx, tx, Duration::from_millis(5)));
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), None);
        let hits = server.hits().len();
        assert!(hits > 0);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(server.hits().len(), hits);
    }
}
