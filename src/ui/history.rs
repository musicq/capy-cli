//! Input history: what the user sent before, recalled with Up/Down in the input box, kept across sessions per project.
//!
//! One file for all projects, ~/.wren/history.jsonl, one JSON object per line: {"project", "text", "ts"}.
//! JSON Lines because appending is just writing one more line: no need to read, change and rewrite the whole file,
//! and several wren sessions can append at the same time (each line goes out in a single write on a file opened in
//! append mode, which the OS keeps from interleaving).
//!
//! History is a convenience: when the file can't be read or written (no HOME, permissions, a full disk),
//! it quietly works in memory for this session and never shows an error

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// How many of this project's entries are kept in memory (the most recent ones)
const MAX_ENTRIES: usize = 500;
/// When the file has grown past this many lines at startup, it's rewritten with only the last TRIM_TO lines
const TRIM_ABOVE: usize = 10_000;
const TRIM_TO: usize = 5_000;

/// One line of the file
#[derive(Serialize, Deserialize)]
struct Entry {
    project: String,
    text: String,
    ts: u64,
}

pub struct History {
    /// The file to append to. None = no HOME, history only lives in memory
    path: Option<PathBuf>,
    /// Which project this session belongs to: the git top-level directory, or the working directory
    project: String,
    /// This project's entries, oldest first
    entries: Vec<String>,
}

impl History {
    /// ~/.wren/history.jsonl. None when HOME isn't set
    pub fn default_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
        Some(PathBuf::from(home).join(".wren").join("history.jsonl"))
    }

    /// Read the file once at startup: keep this project's last MAX_ENTRIES entries, trim the file if it grew too long.
    /// The path is a parameter so tests can use a temp directory instead of the real home
    pub fn load(path: Option<PathBuf>, project: &Path) -> Self {
        let project = project.display().to_string();
        let mut entries = Vec::new();
        if let Some(content) = path.as_ref().and_then(|p| fs::read_to_string(p).ok()) {
            let lines: Vec<&str> = content.lines().collect();
            for line in &lines {
                // Lines that aren't valid (a half-written line after a crash, an older format) are skipped
                let Ok(entry) = serde_json::from_str::<Entry>(line) else {
                    continue;
                };
                if entry.project == project && entries.last() != Some(&entry.text) {
                    entries.push(entry.text);
                }
            }
            if lines.len() > TRIM_ABOVE
                && let Some(path) = &path
            {
                // Failing to trim only means the file stays long; it's tried again next startup
                let _ = trim(path, &lines[lines.len() - TRIM_TO..]);
            }
        }
        let skip = entries.len().saturating_sub(MAX_ENTRIES);
        entries.drain(..skip);
        History {
            path,
            project,
            entries,
        }
    }

    /// This project's entries, oldest first
    pub fn entries(&self) -> &[String] {
        &self.entries
    }

    /// Record a sent input. Blank input and a repeat of the newest entry are skipped (pressing Up should go to
    /// something different every time)
    pub fn record(&mut self, text: &str) {
        if text.trim().is_empty() || self.entries.last().is_some_and(|last| last == text) {
            return;
        }
        self.entries.push(text.to_string());
        if self.entries.len() > MAX_ENTRIES {
            self.entries.remove(0);
        }
        if let Some(path) = &self.path {
            let _ = append(path, &self.project, text);
        }
    }
}

/// Append one entry. The whole line, newline included, goes out in one write call: in append mode each write
/// lands at the end of the file as a unit, so lines from sessions appending at the same time don't mix
fn append(path: &Path, project: &str, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let entry = Entry {
        project: project.to_string(),
        text: text.to_string(),
        ts,
    };
    let mut line = serde_json::to_string(&entry)?;
    line.push('\n');
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())
}

/// Rewrite the file with only these lines. Written to a temp file next to it and renamed over it,
/// so a crash halfway never leaves a cut-off history (rename within a directory is atomic)
fn trim(path: &Path, keep: &[&str]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
    let mut content = keep.join("\n");
    content.push('\n');
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh temp directory per test; the real home is never touched
    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wren-history-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("nested").join("history.jsonl")
    }

    fn line(project: &str, text: &str) -> String {
        serde_json::to_string(&Entry {
            project: project.to_string(),
            text: text.to_string(),
            ts: 1,
        })
        .unwrap()
    }

    #[test]
    fn records_and_appends() {
        let path = temp_file("append");
        let mut history = History::load(Some(path.clone()), Path::new("/p/a"));
        assert!(history.entries().is_empty());
        history.record("first");
        // Blank input and a repeat of the newest entry are skipped
        history.record("  \n ");
        history.record("first");
        history.record("two\nlines");
        history.record("first");
        assert_eq!(history.entries(), ["first", "two\nlines", "first"]);

        // The directory was created; one JSON object per line, multi-line text escaped onto one line
        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 3);
        let entry: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(entry["project"], "/p/a");
        assert_eq!(entry["text"], "two\nlines");
        assert!(entry["ts"].as_u64().unwrap() > 1_600_000_000);
        assert!(content.ends_with('\n'));

        // Next session: the same entries come back
        let again = History::load(Some(path), Path::new("/p/a"));
        assert_eq!(again.entries(), ["first", "two\nlines", "first"]);
    }

    #[test]
    fn loads_only_this_project_and_skips_bad_lines() {
        let path = temp_file("filter");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content = [
            line("/p/a", "a1"),
            line("/p/b", "b1"),
            "not json".to_string(),
            r#"{"project": "/p/a"}"#.to_string(),
            line("/p/a", "a2"),
            line("/p/b", "b2"),
            // Consecutive duplicates (other sessions of the same project) collapse
            line("/p/a", "a2"),
            line("/p/a", "a3"),
        ]
        .join("\n");
        fs::write(&path, content).unwrap();
        let history = History::load(Some(path.clone()), Path::new("/p/a"));
        assert_eq!(history.entries(), ["a1", "a2", "a3"]);
        let other = History::load(Some(path), Path::new("/p/b"));
        assert_eq!(other.entries(), ["b1", "b2"]);
    }

    #[test]
    fn keeps_the_last_500() {
        let path = temp_file("cap");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content: Vec<String> = (0..600).map(|i| line("/p", &format!("e{i}"))).collect();
        fs::write(&path, content.join("\n")).unwrap();
        let mut history = History::load(Some(path), Path::new("/p"));
        assert_eq!(history.entries().len(), MAX_ENTRIES);
        assert_eq!(history.entries()[0], "e100");
        assert_eq!(history.entries()[499], "e599");
        // Recording keeps the cap too
        history.record("new");
        assert_eq!(history.entries().len(), MAX_ENTRIES);
        assert_eq!(history.entries()[0], "e101");
    }

    #[test]
    fn trims_a_long_file() {
        let path = temp_file("trim");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content: Vec<String> = (0..TRIM_ABOVE + 1)
            .map(|i| line("/p", &format!("e{i}")))
            .collect();
        fs::write(&path, content.join("\n")).unwrap();
        let history = History::load(Some(path.clone()), Path::new("/p"));
        // What's in memory comes from the whole file, before trimming
        assert_eq!(history.entries().last().unwrap(), &format!("e{TRIM_ABOVE}"));
        let lines: Vec<String> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(lines.len(), TRIM_TO);
        assert_eq!(
            lines[0],
            line("/p", &format!("e{}", TRIM_ABOVE + 1 - TRIM_TO))
        );
        assert_eq!(
            lines.last().unwrap(),
            &line("/p", &format!("e{TRIM_ABOVE}"))
        );
        // No temp file left behind
        let files = fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(files, 1);

        // At the limit exactly: left alone
        let path = temp_file("no-trim");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content: Vec<String> = (0..TRIM_ABOVE)
            .map(|i| line("/p", &format!("e{i}")))
            .collect();
        fs::write(&path, content.join("\n")).unwrap();
        History::load(Some(path.clone()), Path::new("/p"));
        assert_eq!(
            fs::read_to_string(&path).unwrap().lines().count(),
            TRIM_ABOVE
        );
    }

    #[test]
    fn io_errors_leave_it_in_memory() {
        // No file location at all (no HOME)
        let mut history = History::load(None, Path::new("/p"));
        history.record("x");
        assert_eq!(history.entries(), ["x"]);

        // The path's parent is a file, so the directory can't be created: still works in memory
        let blocker = temp_file("blocked");
        fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        fs::write(&blocker, "").unwrap();
        let mut history = History::load(Some(blocker.join("history.jsonl")), Path::new("/p"));
        history.record("y");
        assert_eq!(history.entries(), ["y"]);
    }
}
