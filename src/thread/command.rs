//! `capy threads`: list this project's threads (or all of them), remove one, prune old ones.
//!
//! Listings read `meta.json` only and mark threads a live process holds; nothing here contacts another capy.
//! The functions take the store, directory and output so tests can run them on a temporary home.

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::time::SystemTime;

use serde::Serialize;

use super::{Error, ThreadStore, ThreadSummary, ago, now_ms};
use crate::cli::{ThreadsAction, ThreadsArgs};
use crate::paths::Home;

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
        Some(ThreadsAction::Rm { id }) => {
            let id = store.resolve(id)?;
            store.remove(id)?;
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
            .map(|row| JsonRow {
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
    for line in lines(&rows, all, now) {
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

/// The text listing, newest first: short id, when, title, model, and `live` for threads a process holds. With
/// `all`, each row also says which project it belongs to
pub fn lines(rows: &[ThreadSummary], all: bool, now: u64) -> Vec<String> {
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
            if row.live {
                line.push_str("  live");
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
            })
            .unwrap();
        journal.user_message(1, None, title, &[]).unwrap();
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
        // Held by a session: marked live
        assert!(first.ends_with("  live"), "{text}");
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
