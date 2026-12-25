//! `~/.capy/sandbox.toml`: what the user opened for a project or for good, and whether there is a sandbox at all.
//!
//! It is a file of its own because an older capy ignores the whole `config.toml` when a section is new to it. It is read
//! again for each command. One that can't be read opens nothing.
//!
//! ```toml
//! enabled = true
//!
//! [[always]]
//! what = "~/notes"
//!
//! [[project]]
//! path = "/home/me/code/taskly"
//! what = "~/code/shared"
//! write = true
//! ```

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};

use crate::paths;

/// How long to wait for another capy that writes the file
const LOCK_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    pub always: Vec<Entry>,
    pub project: Vec<Entry>,
    /// Why nothing of the file counts
    #[serde(skip)]
    pub problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Entry {
    /// Only for a project: its main repository
    #[serde(default)]
    pub path: PathBuf,
    pub what: String,
    #[serde(default)]
    pub write: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            always: Vec::new(),
            project: Vec::new(),
            problem: None,
        }
    }
}

pub fn file(capy: &Path) -> PathBuf {
    capy.join("sandbox.toml")
}

impl Settings {
    pub fn load(capy: &Path) -> Self {
        let text = match std::fs::read_to_string(file(capy)) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Self::default(),
            Err(e) => return Self::broken(e.to_string()),
        };
        toml::from_str(&text).unwrap_or_else(|e: toml::de::Error| {
            let line = e.span().map_or(1, |span| {
                text[..span.start.min(text.len())].matches('\n').count() + 1
            });
            Self::broken(format!("line {line}: {}", e.message()))
        })
    }

    fn broken(problem: String) -> Self {
        Self {
            problem: Some(problem),
            ..Self::default()
        }
    }
}

/// Add an entry (or give one that is there its new `write`), for one project or for good. Everything else in the file
/// stays as the user wrote it
pub fn open(capy: &Path, project: Option<&Path>, what: &str, write: bool) -> io::Result<()> {
    edit(capy, |document| {
        let tables = tables(document, project)?;
        let known = tables.iter_mut().find(|table| is(table, project, what));
        if let Some(table) = known {
            table["write"] = value(write);
            return Ok(());
        }
        let mut table = Table::new();
        if let Some(project) = project {
            table["path"] = value(text(project)?);
        }
        table["what"] = value(what);
        if write {
            table["write"] = value(true);
        }
        tables.push(table);
        Ok(())
    })
}

pub fn close(capy: &Path, project: Option<&Path>, what: &str) -> io::Result<()> {
    edit(capy, |document| {
        tables(document, project)?.retain(|table| !is(table, project, what));
        Ok(())
    })
}

fn text(path: &Path) -> io::Result<String> {
    let text = path.to_str().map(str::to_string);
    text.ok_or_else(|| io::Error::other("the path isn't valid text"))
}

fn tables<'a>(
    document: &'a mut DocumentMut,
    project: Option<&Path>,
) -> io::Result<&'a mut ArrayOfTables> {
    let name = if project.is_some() {
        "project"
    } else {
        "always"
    };
    document
        .entry(name)
        .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
        .as_array_of_tables_mut()
        .ok_or_else(|| io::Error::other(format!("write `{name}` as [[{name}]] tables")))
}

fn is(table: &Table, project: Option<&Path>, what: &str) -> bool {
    let field = |name: &str| table.get(name).and_then(Item::as_str);
    field("what") == Some(what) && project.is_none_or(|p| field("path").map(Path::new) == Some(p))
}

fn edit(capy: &Path, change: impl FnOnce(&mut DocumentMut) -> io::Result<()>) -> io::Result<()> {
    paths::Home::new(capy).ensure_root()?;
    let _lock = lock(capy)?;
    let file = file(capy);
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let mut document: DocumentMut = text
        .parse()
        .map_err(|_| io::Error::other("the file has a mistake; fix it first"))?;
    change(&mut document)?;
    // Through a link, to keep it
    let target = file.canonicalize().unwrap_or(file);
    paths::write_private_atomic(&target, document.to_string().as_bytes())
}

/// Two threads may open something at the same time
fn lock(capy: &Path) -> io::Result<std::fs::File> {
    let file = paths::open_append_private(&capy.join("sandbox.lock"))?;
    let start = std::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
            Err(_) if start.elapsed() > LOCK_WAIT => {
                return Err(io::Error::other("another capy is writing it"));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_opened_is_kept_next_to_what_the_user_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let capy = dir.path().join("capy");
        assert_eq!(Settings::load(&capy), Settings::default());
        let main = Path::new("/code/a");
        open(&capy, None, "ssh", false).unwrap();
        let text = std::fs::read_to_string(file(&capy)).unwrap();
        std::fs::write(file(&capy), format!("# mine\nenabled = false\n{text}")).unwrap();
        open(&capy, Some(main), "/data", false).unwrap();
        open(&capy, Some(main), "/data", true).unwrap();
        open(&capy, Some(Path::new("/code/b")), "/data", false).unwrap();
        let settings = Settings::load(&capy);
        assert!(!settings.enabled);
        assert_eq!(settings.always.len(), 1);
        let entry = |path: &str, write| Entry {
            path: path.into(),
            what: "/data".into(),
            write,
        };
        let projects = [entry("/code/a", true), entry("/code/b", false)];
        assert_eq!(settings.project, projects);

        close(&capy, Some(main), "/data").unwrap();
        close(&capy, None, "ssh").unwrap();
        let settings = Settings::load(&capy);
        assert!(settings.always.is_empty() && settings.project == projects[1..]);
        let text = std::fs::read_to_string(file(&capy)).unwrap();
        assert!(text.starts_with("# mine\n"), "{text}");
    }

    #[test]
    fn a_file_with_a_mistake_opens_nothing_and_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let text = "[[always]]\nwhat = \"ssh\"\nenabled = \n";
        std::fs::write(file(dir.path()), text).unwrap();
        let settings = Settings::load(dir.path());
        assert!(settings.enabled && settings.always.is_empty());
        let problem = settings.problem.unwrap();
        assert!(problem.starts_with("line 3: "), "{problem}");
        assert!(open(dir.path(), None, "gpg", false).is_err());
        assert_eq!(std::fs::read_to_string(file(dir.path())).unwrap(), text);
        // `enabled` in the wrong place, or of the wrong type, doesn't switch it off
        std::fs::write(file(dir.path()), "enabled = \"no\"").unwrap();
        assert!(Settings::load(dir.path()).enabled);
    }
}
