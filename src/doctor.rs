//! `capy doctor`: checks what capy needs and prints it, a line for each thing, ready for a bug report.
//!
//! Three promises, which every line here keeps:
//!
//! - It works when everything else is broken. So each check stands alone, and none can stop the others.
//! - It changes nothing, starts nothing that stays and asks nothing over the network. Whether a folder can be written is
//!   asked, not tried.
//! - It shows no key, no value of a setting and nothing of a thread. MCP servers are only names, and an address isn't
//!   shown at all: a password can be in it.

use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use ratatui::style::Color;
use rustix::fs::{Access, access};
use semver::Version;

use crate::daemon::{self, RunInfo};
use crate::llm::{REGISTRY, Registry};
use crate::paths::{self, Home};
use crate::proto::VERSION;
use crate::sandbox::check::{Checked, check, run_within};
use crate::sandbox::{Facts, account_home, is_odd};
use crate::thread::{ThreadId, ThreadStore};
use crate::ui::{crash, theme};
use crate::update::InstallKind;
use crate::{config_file, mcp};

/// How long a program or another process may take to answer
const LIMIT: Duration = Duration::from_secs(2);
/// Longer texts are other programs' messages
const LONGEST: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    Fine,
    /// It works, but somebody should look at it
    Look,
    Broken,
}

#[derive(Debug, PartialEq)]
struct Line {
    mark: Mark,
    name: String,
    text: String,
}

fn line(mark: Mark, name: &str, text: impl Into<String>) -> Line {
    Line {
        mark,
        name: name.into(),
        text: text.into(),
    }
}

pub fn run() -> ExitCode {
    let lines = all();
    let is_broken = lines.iter().any(|line| line.mark == Mark::Broken);
    let mut stdout = io::stdout();
    let colours = stdout.is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    // Somebody may have read enough: `capy doctor | head -3`
    let _ = stdout.write_all(page(&lines, &homes(), colours).as_bytes());
    match is_broken {
        true => ExitCode::FAILURE,
        false => ExitCode::SUCCESS,
    }
}

fn all() -> Vec<Line> {
    let home = Home::from_env();
    let home = home.as_ref();
    let registry = &*REGISTRY;
    let text = home.and_then(|home| fs::read_to_string(home.config_file()).ok());
    // What has to be waited for, at the same time
    let (sandbox, git, processes) = thread::scope(|scope| {
        let sandbox = scope.spawn(|| sandbox(home, registry));
        let git = scope.spawn(git);
        let processes = scope.spawn(|| processes(home, registry));
        let failed = |name| move |_| vec![line(Mark::Broken, name, "this check crashed")];
        (
            sandbox.join().unwrap_or_else(failed("sandbox")),
            git.join().unwrap_or_else(failed("git")),
            processes.join().unwrap_or_else(failed("processes")),
        )
    });
    let mut lines = vec![version(home), system(), terminal(), home_folder(home)];
    lines.extend(config(home, registry, text.as_deref()));
    lines.extend(model(registry));
    lines.extend(sandbox);
    lines.extend(git);
    lines.extend(servers(text.as_deref().unwrap_or_default()));
    lines.extend(processes);
    lines.push(crashes(home));
    lines
}

// ---------------------------------------------------------------------------------------------------------------
// The page

fn page(lines: &[Line], homes: &[PathBuf], colours: bool) -> String {
    let width = lines.iter().map(|line| line.name.len()).max().unwrap_or(0);
    let mut out = String::new();
    for Line { mark, name, text } in lines {
        let (sign, colour) = match mark {
            Mark::Fine => ("✓", theme::TOOL_OK),
            Mark::Look => ("!", theme::WARNING),
            Mark::Broken => ("✗", theme::ERROR),
        };
        let sign = match colour {
            Color::Rgb(r, g, b) if colours => format!("\x1b[38;2;{r};{g};{b}m{sign}\x1b[0m"),
            _ => sign.to_string(),
        };
        let text = tidy(text, homes);
        out.push_str(&format!("{sign} {name:width$}  {text}\n"));
    }
    let count = |mark| lines.iter().filter(|line| line.mark == mark).count();
    out.push_str(&match (count(Mark::Broken), count(Mark::Look)) {
        (0, 0) => "\nEverything works.\n".to_string(),
        (0, _) => "\nEverything works. Lines with ! are worth a look.\n".to_string(),
        (1, _) => "\n1 problem. See the line with ✗.\n".to_string(),
        (n, _) => format!("\n{n} problems. See the lines with ✗.\n"),
    });
    out
}

/// The home folder as it is written and as it really is, and the account's: the user's name is in it, also when HOME is
/// something else
fn homes() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let real = home.as_ref().and_then(|home| home.canonicalize().ok());
    let homes = [real, home, account_home()].into_iter().flatten();
    let mut homes: Vec<PathBuf> = homes.collect();
    // "/" is in every path
    homes.retain(|home| home.is_absolute() && home.parent().is_some());
    // One can be the end of the other: /private/tmp/me and /tmp/me
    homes.sort_by_key(|home| std::cmp::Reverse(home.as_os_str().len()));
    homes
}

/// One line without control characters, not too long, with `~` for the home folder wherever that stands in it
fn tidy(text: &str, homes: &[PathBuf]) -> String {
    let mut text = text.to_string();
    for home in homes {
        let home = home.to_string_lossy();
        let mut rest = text.as_str();
        let mut out = String::new();
        while let Some(at) = rest.find(&*home) {
            let (before, found) = rest.split_at(at);
            let after = &found[home.len()..];
            // Not /home/me2, nor a folder of that name in another one
            let is_whole = !after.starts_with(|c: char| c.is_alphanumeric() || "-_.".contains(c))
                && !before.ends_with(|c: char| c.is_alphanumeric() || "-_.".contains(c));
            out.push_str(before);
            out.push_str(if is_whole { "~" } else { &home });
            rest = after;
        }
        out.push_str(rest);
        text = out;
    }
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let text = lines.collect::<Vec<_>>().join("; ");
    let mut text: String = text.chars().filter(|&c| !is_odd(c)).collect();
    if let Some((end, _)) = text.char_indices().nth(LONGEST) {
        text.truncate(end);
        text.push('…');
    }
    text
}

// ---------------------------------------------------------------------------------------------------------------
// The checks

fn version(home: Option<&Home>) -> Line {
    let Ok(exe) = std::env::current_exe() else {
        return line(Mark::Fine, "version", VERSION);
    };
    let exe = exe.canonicalize().unwrap_or(exe);
    let root = home.map(Home::root).unwrap_or(Path::new("/nowhere"));
    let kind = match InstallKind::detect(&exe, root, cfg!(debug_assertions)) {
        InstallKind::Managed => "updates itself",
        InstallKind::Dev => "a development build",
        InstallKind::Homebrew => "from Homebrew",
        InstallKind::Cargo => "from cargo",
        InstallKind::Npm => "from npm",
        InstallKind::Other => "installed by hand",
    };
    let text = format!("capy {VERSION}, {kind}: {}", exe.display());
    line(Mark::Fine, "version", text)
}

fn system() -> Line {
    let system = rustix::system::uname();
    let text = format!(
        "{} {}, {}",
        system.sysname().to_string_lossy(),
        system.release().to_string_lossy(),
        std::env::consts::ARCH
    );
    line(Mark::Fine, "system", text)
}

fn terminal() -> Line {
    let text = match crash::terminal() {
        known if known.is_empty() => "none (TERM isn't set)".to_string(),
        known => known,
    };
    line(Mark::Fine, "terminal", text)
}

fn may(path: &Path, what: Access) -> bool {
    access(path, what).is_ok()
}

fn home_folder(home: Option<&Home>) -> Line {
    let say = |mark, text: String| line(mark, "home", text);
    let Some(home) = home else {
        let text = "none: neither HOME nor CAPY_HOME is set, so capy can't save anything";
        return say(Mark::Broken, text.into());
    };
    let root = home.root();
    let shown = root.display();
    let write = Access::READ_OK | Access::WRITE_OK | Access::EXEC_OK;
    let meta = match root.metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let above = root.ancestors().skip(1).find(|dir| dir.exists());
            let above = above.unwrap_or(Path::new("/"));
            return match may(above, Access::WRITE_OK | Access::EXEC_OK) {
                true => say(Mark::Fine, format!("{shown}, not made yet")),
                false => {
                    let above = above.display();
                    let text = format!("{shown} can't be made: {above} isn't writable");
                    say(Mark::Broken, text)
                }
            };
        }
        Err(e) => return say(Mark::Broken, format!("{shown} can't be read ({e})")),
    };
    if let Err(e) = paths::check_not_shared(root) {
        return say(Mark::Broken, e.to_string());
    }
    let inside = [home.threads_dir(), home.run_dir(), home.logs_dir()];
    let inside = inside.iter().map(PathBuf::as_path);
    let mut dirs = std::iter::once(root).chain(inside.filter(|dir| dir.exists()));
    if let Some(dir) = dirs.find(|dir| !may(dir, write)) {
        return say(Mark::Broken, format!("{} isn't writable", dir.display()));
    }
    let mode = meta.permissions().mode() & 0o777;
    say(Mark::Fine, format!("{shown}, mode {mode:o}"))
}

fn config(home: Option<&Home>, registry: &Registry, text: Option<&str>) -> Vec<Line> {
    let say = |mark, text: String| line(mark, "config", text);
    let Some(file) = home.map(Home::config_file) else {
        return vec![say(Mark::Fine, "none".into())];
    };
    let shown = file.display();
    // Both have the file's name in them, and never a value
    let mut lines = vec![match (registry.problem(), &registry.warning) {
        (Some(problem), _) => say(Mark::Broken, problem.into()),
        (None, Some(warning)) => say(Mark::Look, warning.trim_start_matches("⚠ ").into()),
        (None, None) if text.is_none() => say(
            Mark::Fine,
            format!("{shown}, not there: the defaults count"),
        ),
        (None, None) => say(Mark::Fine, shown.to_string()),
    }];
    if text.is_some_and(config_file::has_secret) && others_can_read(&file) {
        let text = format!("there is a key in it, and others can read it: chmod 600 {shown}");
        lines.push(say(Mark::Look, text));
    }
    lines
}

/// Not when the folder keeps them out
fn others_can_read(file: &Path) -> bool {
    let mode = |path: &Path| path.metadata().map_or(0, |meta| meta.permissions().mode());
    let (dir, file) = (mode(file.parent().unwrap_or(file)), mode(file));
    (file & 0o040 != 0 && dir & 0o010 != 0) || (file & 0o004 != 0 && dir & 0o001 != 0)
}

/// The model that capy starts with, and the keys
fn model(registry: &Registry) -> Vec<Line> {
    // The defaults would be shown, and they aren't what the file says
    if registry.problem().is_some() {
        let text = "not known while the config file can't be used, nor are the keys";
        return vec![line(Mark::Look, "model", text)];
    }
    let mut lines = vec![line(Mark::Fine, "model", registry.startup().name())];
    lines.extend(keys(registry));
    lines
}

fn keys(registry: &Registry) -> Vec<Line> {
    let found = registry.keys_in_use().into_iter();
    let lines = found.map(|key| {
        let (mark, text) = match key.source {
            Some(source) => {
                let text = match source.strip_prefix("env ") {
                    Some(name) => format!("key from {name}"),
                    None if source == "config file" => "key in the config file".to_string(),
                    None => source,
                };
                (Mark::Fine, text)
            }
            None => {
                let set = format!("no key: set {}", key.variables.join(" or "));
                match key.ant {
                    true => (
                        Mark::Look,
                        format!("{set}, unless you are signed in with ant"),
                    ),
                    // Without the first one nothing goes. The others are only offered
                    false if key.starts => (Mark::Broken, set),
                    false => (Mark::Look, set),
                }
            }
        };
        line(mark, &format!("key {}", key.provider), text)
    });
    lines.collect()
}

fn sandbox(home: Option<&Home>, registry: &Registry) -> Vec<Line> {
    let say = |mark, text: String| line(mark, "sandbox", text);
    let Some(home) = home else {
        let text = "not tested: capy needs a home folder for it";
        return vec![say(Mark::Look, text.into())];
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(e) => {
            let text = format!("not tested: the current folder can't be read ({e})");
            return vec![say(Mark::Broken, text)];
        }
    };
    let facts = Facts::from_env(home, registry.key_names());
    let (checked, problem) = check(&cwd, facts, LIMIT);
    let mut lines = vec![match checked {
        Checked::Works { by, help: None } => say(Mark::Fine, format!("{by}: a command runs in it")),
        Checked::Works {
            by,
            help: Some(help),
        } => say(Mark::Look, format!("{by}: a command runs in it. {help}")),
        Checked::Off => say(Mark::Look, "switched off in sandbox.toml".into()),
        #[cfg(target_os = "macos")]
        Checked::Inside => {
            let text = "capy runs inside another one, so its own can't start. Commands reach what that one lets them";
            say(Mark::Look, text.into())
        }
        Checked::Broken { reason, help } => {
            let help = help.map(|help| format!(". {help}")).unwrap_or_default();
            let text = format!("commands run without one: {reason}{help}");
            say(Mark::Broken, text)
        }
    }];
    if let Some(problem) = problem {
        // `line 3: …`, and what follows can quote the file
        let place = problem.split(": ").next().unwrap_or_default();
        let text = format!("sandbox.toml can't be used, so what it opens is closed: {place}");
        lines.push(say(Mark::Look, text));
    }
    lines
}

fn git() -> Vec<Line> {
    use std::os::unix::process::CommandExt;

    let run = |program: &str, arg: &str| {
        let mut command = Command::new(program);
        command.arg(arg).process_group(0);
        run_within(command, LIMIT)
    };
    let missing = |why: &str| {
        let text = format!("{why}. Without it /undo can't bring back what commands changed");
        vec![line(Mark::Look, "git", text)]
    };
    // Apple's /usr/bin/git without Apple's tools opens a window that offers to install them
    let is_apples = cfg!(target_os = "macos")
        && find_program("git").is_some_and(|path| path == Path::new("/usr/bin/git"));
    if is_apples && run("/usr/bin/xcode-select", "-p").is_err() {
        return missing("not installed: xcode-select --install");
    }
    vec![match run("git", "--version") {
        Ok(text) => {
            let version = text.trim().trim_start_matches("git version ");
            line(Mark::Fine, "git", version)
        }
        Err(problem) if problem == "isn't there" => return missing("not found"),
        Err(problem) => line(Mark::Broken, "git", problem),
    }]
}

fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let mut files = std::env::split_paths(&path).map(|dir| dir.join(name));
    files.find(|file| file.is_file() && may(file, Access::EXEC_OK))
}

fn servers(config: &str) -> Vec<Line> {
    let (servers, warnings) = mcp::configured(config);
    let names: Vec<String> = servers
        .into_iter()
        .map(|(name, enabled)| match enabled {
            true => name,
            false => format!("{name} (off)"),
        })
        .collect();
    let mut lines = Vec::new();
    if !names.is_empty() || warnings.is_empty() {
        let text = match names.is_empty() {
            true => "none".to_string(),
            // Starting them would be more than a look
            false => format!("{} (not started here)", names.join(", ")),
        };
        lines.push(line(Mark::Fine, "MCP", text));
    }
    let warnings = warnings.iter().map(|w| w.trim_start_matches("MCP server "));
    lines.extend(warnings.map(|w| line(Mark::Look, "MCP", w)));
    lines
}

fn processes(home: Option<&Home>, registry: &Registry) -> Vec<Line> {
    let say = |mark, text: String| line(mark, "processes", text);
    let running = home.map(running).unwrap_or_default();
    let mut lines = Vec::new();
    let mut versions: Vec<&str> = running
        .iter()
        .map(|(_, info)| info.version.as_str())
        .collect();
    versions.sort_unstable();
    versions.dedup();
    let own = Version::parse(VERSION).ok();
    let is_older = |info: &RunInfo| Version::parse(&info.version).ok() < own;
    let older = running.iter().filter(|(_, info)| is_older(info)).count();
    let off = match daemon::wanted(registry) {
        true => "",
        false => ". They are switched off",
    };
    lines.push(match running.len() {
        0 => say(Mark::Fine, format!("none runs in the background{off}")),
        n => {
            let versions = versions.join(" and ");
            let text = format!("{n} in the background, capy {versions}{off}");
            match older {
                0 => say(Mark::Fine, text),
                older => say(Mark::Look, format!("{text}. {older} older than this capy")),
            }
        }
    });
    let Some(home) = home else { return lines };
    // All at once: ten that hang take no longer than one
    let silent = thread::scope(|scope| {
        let asked: Vec<_> = running
            .iter()
            .map(|(id, info)| scope.spawn(move || (id, info, answers(home, *id))))
            .collect();
        let asked = asked.into_iter().filter_map(|asked| asked.join().ok());
        let silent = asked.filter(|(_, _, answers)| !answers);
        silent
            .map(|(id, info, _)| (id, info.pid))
            .collect::<Vec<_>>()
    });
    lines.extend(silent.into_iter().map(|(id, pid)| {
        let id = id.short();
        let text =
            format!("process {pid} doesn't answer. To end it: capy threads stop {id} --force");
        say(Mark::Broken, text)
    }));
    lines
}

/// The processes that have a thread. A dead one's file is still there, but its lock is free
fn running(home: &Home) -> Vec<(ThreadId, RunInfo)> {
    let store = ThreadStore::new(home.clone());
    let mut running = RunInfo::all(home);
    running.retain(|(id, _)| store.is_live(*id));
    running
}

/// Whether the thread's process takes a connection and lets go of it when nothing is said: daemon/conn.rs does that for
/// a probe. It isn't a client then, so nothing in the process changes, whatever its version
fn answers(home: &Home, id: ThreadId) -> bool {
    let store = ThreadStore::new(home.clone());
    let deadline = Instant::now() + LIMIT;
    let (send, answered) = mpsc::channel();
    let socket = {
        let home = home.clone();
        move || Some(RunInfo::read(&home, id)?.socket)
    };
    // Connecting to a process that hangs can take for ever. The thread ends with this one
    thread::spawn(move || {
        while Instant::now() < deadline {
            if socket().is_some_and(|socket| probe(&socket).is_ok()) {
                let _ = send.send(());
                return;
            }
            // It may just be starting
            thread::sleep(Duration::from_millis(50));
        }
    });
    // Or it has just ended
    answered.recv_timeout(LIMIT).is_ok() || !store.is_live(id)
}

fn probe(socket: &Path) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(LIMIT))?;
    stream.shutdown(std::net::Shutdown::Write)?;
    match stream.read(&mut [0; 1])? {
        0 => Ok(()),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

fn crashes(home: Option<&Home>) -> Line {
    let reports = home.map(|home| crash::reports(&home.logs_dir()));
    let reports = reports.unwrap_or_default();
    let Some(newest) = reports.last() else {
        return line(Mark::Fine, "crashes", "no report");
    };
    let newest = newest.display();
    let text = match reports.len() {
        1 => format!("1 report: {newest}"),
        n => format!("{n} reports, the newest: {newest}"),
    };
    line(Mark::Look, "crashes", text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_home_folder_is_a_tilde_wherever_it_stands() {
        let homes = [PathBuf::from("/private/home/me"), PathBuf::from("/home/me")];
        for (text, shown) in [
            ("/home/me/.capy", "~/.capy"),
            ("/home/me", "~"),
            (
                "can't read '/home/me/a' and /home/me/b",
                "can't read '~/a' and ~/b",
            ),
            ("/private/home/me/x", "~/x"),
            // Other folders
            ("/home/me2/x", "/home/me2/x"),
            ("/srv/home/me/x", "/srv/home/me/x"),
            ("/home/me.old", "/home/me.old"),
        ] {
            assert_eq!(tidy(text, &homes), shown);
        }
    }

    #[test]
    fn what_another_program_says_is_one_short_line() {
        assert_eq!(tidy("fails: a\n\n  b\x1b[2J\n", &[]), "fails: a; b[2J");
        let long = tidy(&"é".repeat(2 * LONGEST), &[]);
        assert_eq!(long.chars().count(), LONGEST + 1);
    }

    #[test]
    fn the_last_line_counts_what_is_broken() {
        let lines = |marks: &[Mark]| -> Vec<Line> {
            marks.iter().map(|&mark| line(mark, "git", "x")).collect()
        };
        let last = |marks: &[Mark]| {
            let page = page(&lines(marks), &[], false);
            page.lines().last().unwrap().to_string()
        };
        use Mark::{Broken, Fine, Look};
        assert_eq!(last(&[Fine]), "Everything works.");
        let look = "Everything works. Lines with ! are worth a look.";
        assert_eq!(last(&[Fine, Look]), look);
        assert_eq!(last(&[Broken, Look]), "1 problem. See the line with ✗.");
        assert_eq!(last(&[Broken, Broken]), "2 problems. See the lines with ✗.");
        assert!(page(&lines(&[Fine]), &[], false).starts_with("✓ git  x\n"));
        assert!(page(&lines(&[Fine]), &[], true).starts_with("\x1b[38;2;"));
    }
}
