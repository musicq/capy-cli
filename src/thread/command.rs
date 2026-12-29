//! `capy threads`: list this project's threads (or all of them), stop or remove one, prune old ones.
//!
//! Listings read `meta.json`, and `run/<id>.json` for what the threads that a live process holds are doing. Only `stop`
//! contacts another capy (daemon/stop.rs).
//! The functions take the store, directory and output so tests can run them on a temporary home.

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::time::SystemTime;

use serde::Serialize;

use super::{Error, ThreadStore, ThreadSummary, ago, now_ms};
use crate::cli::{ThreadsAction, ThreadsArgs};
use crate::daemon::RunInfo;
use crate::paths::Home;
use crate::proto::VERSION;
use crate::session::State;

/// Run `capy threads …` in the current directory with the real capy home
pub fn run(args: &ThreadsArgs, keep_days: u32) -> ExitCode {
    let Some(home) = Home::from_env() else {
        eprintln!("capy: neither CAPY_HOME nor HOME is set, so there are no threads");
        return ExitCode::FAILURE;
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(e) => {
            eprintln!("capy: can't read the working directory: {e}");
            return ExitCode::FAILURE;
        }
    };
    let project = crate::prompt::project_dir(&cwd);
    let store = ThreadStore::new(home);
    let mut out = std::io::stdout().lock();
    match execute(&store, &project, args, keep_days, &mut out) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("capy: {e}");
            ExitCode::FAILURE
        }
    }
}

pub fn execute(
    store: &ThreadStore,
    project: &Path,
    args: &ThreadsArgs,
    keep_days: u32,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match &args.action {
        None => list(store, project, args.all, args.json, out),
        Some(ThreadsAction::Stop { id, force }) => {
            let id = store.resolve(id)?;
            let done = crate::daemon::stop::stop(store, id, *force);
            writeln!(out, "{}", done.map_err(std::io::Error::other)?)?;
            Ok(())
        }
        Some(ThreadsAction::Rm { id }) => {
            let id = store.resolve(id)?;
            store.remove(id).map_err(|e| match e {
                // It lingers for a while after the last client left
                Error::Locked(_) if RunInfo::read(store.home(), id).is_some() => {
                    let short = id.short();
                    Error::Io(std::io::Error::other(format!(
                        "thread {short} still has a running process. End it first: capy threads stop {short}"
                    )))
                }
                e => e,
            })?;
            writeln!(out, "Removed thread {}", id.short())?;
            Ok(())
        }
        Some(ThreadsAction::Prune) => {
            if keep_days == 0 {
                writeln!(
                    out,
                    "[threads] keep_days = 0 keeps every thread; nothing to prune"
                )?;
                return Ok(());
            }
            let report = store.prune(keep_days, SystemTime::now())?;
            let noun = |n: usize| if n == 1 { "thread" } else { "threads" };
            write!(
                out,
                "Removed {} {} with no activity in {keep_days} days",
                report.removed.len(),
                noun(report.removed.len())
            )?;
            if !report.skipped_live.is_empty() {
                write!(out, " (kept {} in use)", report.skipped_live.len())?;
            }
            writeln!(out)?;
            Ok(())
        }
    }
}

/// One row of `capy threads --json`
#[derive(Serialize)]
struct JsonRow<'a> {
    id: String,
    short_id: String,
    title: &'a str,
    workspace_root: &'a Path,
    project_dir: &'a Path,
    model: Option<&'a str>,
    effort: Option<&'a str>,
    created_ms: u64,
    updated_ms: u64,
    turns: u64,
    last_outcome: Option<super::TurnOutcome>,
    live: bool,
    /// What the thread's process is doing: `idle`, `running` or `approval`. Null without one, or when the process
    /// doesn't say (a TUI that hosts the thread itself)
    state: Option<State>,
    /// Background tasks that run in it
    tasks: Option<usize>,
    pid: Option<u32>,
    /// The capy version of that process
    version: Option<String>,
}

/// What a listing says about a thread that a process has open
#[derive(Debug, Clone, PartialEq)]
pub enum Live {
    /// Hosted by a TUI without a background process: no other client can get in, and it doesn't say what it is doing
    Closed,
    Open(RunInfo),
}

impl Live {
    pub fn of(store: &ThreadStore, row: &ThreadSummary) -> Option<Self> {
        let info = || RunInfo::read(store.home(), row.meta.id);
        row.live.then(|| info().map_or(Live::Closed, Live::Open))
    }

    pub fn label(&self) -> &'static str {
        match self {
            Live::Closed => "in use",
            Live::Open(info) => match info.state {
                State::Idle => "idle",
                State::Running => "running",
                State::Approval => "waiting for approval",
            },
        }
    }

    /// The same, how many background tasks run in it, and which version it is if that isn't this one: it switches when
    /// it is next idle
    fn long_label(&self) -> String {
        let mut label = self.label().to_string();
        if let Live::Open(info) = self {
            label += &match info.tasks {
                0 => String::new(),
                1 => " · 1 task running".to_string(),
                n => format!(" · {n} tasks running"),
            };
            if info.version != VERSION {
                label += &format!(" (capy {})", info.version);
            }
        }
        label
    }
}

fn list(
    store: &ThreadStore,
    project: &Path,
    all: bool,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let rows = if all {
        store.list()?
    } else {
        store.list_project(project)?
    };
    if json {
        let rows: Vec<JsonRow> = rows
            .iter()
            .map(|row| {
                (
                    row,
                    RunInfo::read(store.home(), row.meta.id).filter(|_| row.live),
                )
            })
            .map(|(row, info)| JsonRow {
                id: row.meta.id.to_string(),
                short_id: row.meta.id.short(),
                title: &row.meta.title,
                workspace_root: &row.meta.workspace_root,
                project_dir: &row.meta.project_dir,
                model: row.meta.model.as_deref(),
                effort: row.meta.effort.as_deref(),
                created_ms: row.meta.created_ms,
                updated_ms: row.meta.updated_ms,
                turns: row.meta.turns,
                last_outcome: row.meta.last_outcome,
                live: row.live,
                state: info.as_ref().map(|info| info.state),
                tasks: info.as_ref().map(|info| info.tasks),
                pid: info.as_ref().map(|info| info.pid),
                version: info.map(|info| info.version),
            })
            .collect();
        let text = serde_json::to_string_pretty(&rows).map_err(std::io::Error::other)?;
        writeln!(out, "{text}")?;
        return Ok(());
    }
    if rows.is_empty() {
        let scope = if all { "" } else { " in this project" };
        writeln!(out, "No threads{scope} yet")?;
        return Ok(());
    }
    let now = now_ms();
    let live: Vec<Option<Live>> = rows.iter().map(|row| Live::of(store, row)).collect();
    for line in lines(&rows, &live, all, now) {
        writeln!(out, "{line}")?;
    }
    if !all {
        writeln!(
            out,
            "\nContinue the newest with `capy -c`, or one with `capy -r ID`"
        )?;
    }
    Ok(())
}

/// The text listing, newest first: short id, when, title, model, and for threads a process holds what it is doing and
/// how many background tasks it has.
/// With `all`, each row also says which project it belongs to
fn lines(rows: &[ThreadSummary], live: &[Option<Live>], all: bool, now: u64) -> Vec<String> {
    let when: Vec<String> = rows.iter().map(|r| ago(r.meta.updated_ms, now)).collect();
    let when_width = when.iter().map(|w| w.chars().count()).max().unwrap_or(0);
    let titles: Vec<String> = rows.iter().map(|r| title(&r.meta.title, 50)).collect();
    let title_width = titles.iter().map(|t| t.chars().count()).max().unwrap_or(0);
    let models: Vec<&str> = rows
        .iter()
        .map(|r| r.meta.model.as_deref().unwrap_or("-"))
        .collect();
    let model_width = models.iter().map(|m| m.chars().count()).max().unwrap_or(0);
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            let mut line = format!(
                "{}  {:<when_width$}  {:<title_width$}  {:<model_width$}",
                row.meta.id.short(),
                when[i],
                titles[i],
                models[i],
            );
            if all {
                line.push_str("  ");
                line.push_str(&crate::ui::tilde(&row.meta.project_dir, home.as_deref()));
            }
            if let Some(live) = &live[i] {
                line.push_str("  ");
                line.push_str(&live.long_label());
            }
            line.trim_end().to_string()
        })
        .collect()
}

/// A title cut to `width` characters ("…" at the end), or a placeholder for an empty one
pub fn title(title: &str, width: usize) -> String {
    if title.is_empty() {
        return "(no title)".to_string();
    }
    if title.chars().count() <= width {
        return title.to_string();
    }
    let mut cut: String = title.chars().take(width.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Home;
    use crate::prompt::SessionPrompt;
    use crate::thread::{RecordBody, ThreadId, ThreadStarted};

    /// A store with one thread in `project` titled `title`; its lock is returned too
    fn thread(
        store: &ThreadStore,
        project: &Path,
        title: &str,
    ) -> (ThreadId, super::super::ThreadLock) {
        let id = ThreadId::new();
        let lock = store.lock(id).unwrap();
        let prompt = SessionPrompt::capture_in(project.to_path_buf()).unwrap();
        let mut journal = store
            .create(&lock, ThreadStarted::new(id, &prompt, &[]))
            .unwrap();
        journal
            .append(RecordBody::TurnStarted {
                turn: 1,
                model: "anthropic/claude-opus-5-5".into(),
                effort: None,
                kind: None,
            })
            .unwrap();
        let message = crate::thread::journal::UserMessage {
            turn: 1,
            client_msg_id: None,
            shown: title.to_string(),
            content: Vec::new(),
            waiting: None,
            tasks: Vec::new(),
            commands: Vec::new(),
            from_capy: false,
            note: false,
        };
        journal.user_message(message, &[]).unwrap();
        (id, lock)
    }

    fn run(
        store: &ThreadStore,
        project: &Path,
        args: &[&str],
        keep_days: u32,
    ) -> Result<String, Error> {
        use clap::Parser;
        let cli = crate::cli::Cli::try_parse_from(
            std::iter::once("capy")
                .chain(std::iter::once("threads"))
                .chain(args.iter().copied()),
        )
        .unwrap();
        let Some(crate::cli::Command::Threads(args)) = cli.command else {
            panic!("not threads");
        };
        let mut out = Vec::new();
        execute(store, project, &args, keep_days, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn list_rm_and_prune() {
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(Home::new(dir.path().join("capy")));
        let (here, there) = (dir.path().join("here"), dir.path().join("there"));
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&there).unwrap();
        let here = here.canonicalize().unwrap();
        let there = there.canonicalize().unwrap();
        let (mine, mine_lock) = thread(&store, &here, "fix the failing test");
        let (other, other_lock) = thread(&store, &there, "write docs");
        drop(other_lock);

        let text = run(&store, &here, &[], 90).unwrap();
        let first = text.lines().next().unwrap();
        assert!(
            first.starts_with(&format!(
                "{}  just now  fix the failing test  anthropic/claude-opus-5-5",
                mine.short()
            )),
            "{text}"
        );
        // Held by a process that doesn't say more
        assert!(first.ends_with("  in use"), "{text}");
        // One that does
        let info = |state, version: &str| RunInfo {
            thread: mine,
            pid: 7,
            version: version.into(),
            protocol: crate::proto::PROTOCOL,
            socket: "/nowhere".into(),
            state,
            tasks: 0,
            started_ms: 0,
            switching: None,
        };
        let path = store.home().run_info_file(mine);
        for (state, version, shown) in [
            (State::Idle, VERSION, "  idle"),
            (State::Running, VERSION, "  running"),
            (State::Approval, VERSION, "  waiting for approval"),
            (State::Running, "0.0.9", "  running (capy 0.0.9)"),
        ] {
            let bytes = serde_json::to_vec(&info(state, version)).unwrap();
            std::fs::write(&path, bytes).unwrap();
            let text = run(&store, &here, &[], 90).unwrap();
            assert!(text.lines().next().unwrap().ends_with(shown), "{text}");
        }
        let json = run(&store, &here, &["--json"], 90).unwrap();
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            (&json[0]["live"], &json[0]["state"]),
            (&true.into(), &"running".into())
        );
        assert_eq!(
            (&json[0]["pid"], &json[0]["version"]),
            (&7.into(), &"0.0.9".into())
        );
        // Nobody has it: whatever a dead process left says nothing
        std::fs::copy(&path, store.home().run_info_file(other)).unwrap();
        let json = run(&store, &there, &["--json"], 90).unwrap();
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            (&json[0]["live"], &json[0]["state"]),
            (&false.into(), &serde_json::Value::Null)
        );
        assert_eq!(
            run(&store, &here, &["stop", &other.short()], 90).unwrap(),
            format!("Thread {} isn't running\n", other.short())
        );
        let refused = run(&store, &here, &["rm", &mine.short()], 90).unwrap_err();
        assert!(
            refused
                .to_string()
                .ends_with(&format!("End it first: capy threads stop {}", mine.short())),
            "{refused}"
        );
        std::fs::remove_file(&path).unwrap();
        let refused = run(&store, &here, &["stop", &mine.short(), "--force"], 90).unwrap_err();
        assert!(
            refused.to_string().contains("without a background process"),
            "{refused}"
        );
        assert!(!text.contains("write docs"));
        assert!(text.contains("capy -c"));
        let all = run(&store, &here, &["--all"], 90).unwrap();
        assert!(
            all.contains("write docs") && all.contains("fix the failing test"),
            "{all}"
        );

        // rm refuses a live thread, removes another
        let refused = run(&store, &here, &["rm", &mine.short()], 90).unwrap_err();
        assert!(matches!(refused, Error::Locked(_)), "{refused}");
        assert_eq!(
            run(&store, &here, &["rm", &other.to_string()], 90).unwrap(),
            format!("Removed thread {}\n", other.short())
        );
        assert!(matches!(
            run(&store, &here, &["rm", "ffff"], 90),
            Err(Error::NotFound(_))
        ));

        assert_eq!(
            run(&store, &here, &["prune"], 0).unwrap(),
            "[threads] keep_days = 0 keeps every thread; nothing to prune\n"
        );
        // Nothing is old yet
        assert_eq!(
            run(&store, &here, &["prune"], 90).unwrap(),
            "Removed 0 threads with no activity in 90 days\n"
        );
        drop(mine_lock);
        assert_eq!(
            run(&store, &there, &[], 90).unwrap(),
            "No threads in this project yet\n"
        );
    }

    #[test]
    fn titles_are_cut_and_never_empty() {
        assert_eq!(title("", 10), "(no title)");
        assert_eq!(title("short", 10), "short");
        assert_eq!(title("a long title here", 10), "a long ti…");
    }
}
