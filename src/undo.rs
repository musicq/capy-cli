//! What capy did to the files, step by step, and taking it back (docs/design/undo.md).
//!
//! A step is one call of `edit_file` or `write_file`, or one command. Its record says what each file was right before and
//! right after it. For a command, [`store`] finds out which files changed. From these steps and the files as they are now, [`rule`] decides which files go back; [`disk`] does it.
//! [`recorder`] makes the records, on a thread of its own.
//!
//! The rule above all others: what isn't capy's never vanishes. A file that capy can't be sure about stays.

pub mod changes;
mod commands;
pub mod contents;
pub mod diff;
pub mod disk;
pub mod git;
pub mod recorder;
pub mod rule;
mod sha1;
mod store;

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A larger file is only known by its size and time
pub const MAX_FILE: u64 = 10 * 1024 * 1024;

/// A file, as an absolute path without links in its folders. In JSON it is text, or a list of bytes if it isn't UTF-8
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FilePath(pub PathBuf);

impl FilePath {
    /// As it is shown: relative to `root` if it is in it
    pub fn shown(&self, root: &Path) -> String {
        let path = self.0.strip_prefix(root).unwrap_or(&self.0);
        path.display().to_string()
    }
}

impl std::ops::Deref for FilePath {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Serialize for FilePath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.to_str() {
            Some(text) => serializer.serialize_str(text),
            None => self.0.as_os_str().as_bytes().serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for FilePath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Either {
            Text(String),
            Bytes(Vec<u8>),
        }
        Ok(FilePath(match Either::deserialize(deserializer)? {
            Either::Text(text) => text.into(),
            Either::Bytes(bytes) => OsString::from_vec(bytes).into(),
        }))
    }
}

/// What is at a path. Two of these are equal if the files are. Where nothing is, or a folder, there is no state
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "snake_case")]
pub enum State {
    File {
        /// Git's name for this content (the SHA-1 of a blob)
        id: String,
        /// Whether it can be executed
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        x: bool,
    },
    /// The link itself: its content is where it points to
    Link { id: String },
    /// capy has no copy of it
    Other { why: NoCopy, size: u64, time: i64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoCopy {
    Large,
    Special,
    /// Git ignored it when the step began
    Ignored,
    #[serde(other)]
    Unreadable,
}

impl State {
    /// The name of its content, if capy has that
    pub fn id(&self) -> Option<&str> {
        match self {
            State::File { id, .. } | State::Link { id } => Some(id),
            State::Other { .. } => None,
        }
    }
}

/// What a step did to a file. None: it wasn't there
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub path: FilePath,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<State>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<State>,
    /// The rights of the file before, for when it has to be made again
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    /// Git changed it, because it went to another commit
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_git: bool,
    /// It isn't from the command: it is older than the command
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub came: bool,
    /// Somebody else changed it in the moment before or after the step. What is in it isn't only capy's
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub theirs: bool,
}

/// The journal's record of a step. It is written twice: before anything changes, and with `done` afterwards
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileStep {
    pub turn: u64,
    /// Empty for what changed between the steps while `tasks` ran
    pub call_id: String,
    /// `files` is what happened, not only what it was before
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Change>,
    /// Too many files for the journal: the content with this name lists them
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more: Option<String>,
    /// The command, as it is shown
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran: Option<String>,
    /// All files before it, as git's name for a tree. For when capy doesn't live to see its end, and for what the
    /// command read
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// Ignored files that it changed
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<FilePath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitMove>,
    /// Why it isn't known what it changed, for the user
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown: Option<String>,
    /// These background tasks ran meanwhile. It isn't capy's step then
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<u64>,
}

/// A command that committed, or went to another commit
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitMove {
    /// The branch, or the beginning of the commit's name
    pub from: String,
    pub to: String,
    /// Not only by committing
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moved: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<Commit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub id: String,
    pub title: String,
}

/// A step as the rule sees it
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Step {
    pub files: Vec<Change>,
    /// Its end isn't known: `after` says nothing
    pub open: bool,
    /// The command that ran, for the user
    pub ran: Option<String>,
    /// More of its files, see [`FileStep::more`]
    pub more: Option<String>,
    /// Where git went, for the user
    pub branch: Option<String>,
    /// It isn't capy's: files that changed between the steps
    pub outside: Option<Outside>,
    /// All files before it, see [`FileStep::tree`]
    pub tree: Option<String>,
    /// What the command could read and nobody can any more: files that were there before it, and aren't now, or are
    /// different. None: this can't be found out
    pub read: Option<Vec<(FilePath, State)>>,
}

/// Without what only an undo has to know: whose tasks ran meanwhile, and what the command read
impl From<&FileStep> for Step {
    fn from(step: &FileStep) -> Self {
        let ids: Vec<String> = step.tasks.iter().map(u64::to_string).collect();
        let s = if ids.len() == 1 { "" } else { "s" };
        Step {
            files: step.files.clone(),
            open: !step.done,
            ran: step.ran.clone(),
            more: step.more.clone(),
            branch: step.git.as_ref().map(|git| git.to.clone()),
            outside: (!ids.is_empty()).then(|| Outside {
                ran: format!("task{s} {}", ids.join(" and ")),
                named: false,
            }),
            tree: step.tree.clone(),
            read: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outside {
    /// What ran meanwhile, for the user
    pub ran: String,
    /// It is stopped now, so the user has to know what it leaves
    pub named: bool,
}

/// Why a file stays as it is
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    /// Somebody else changed it, between capy's steps or after them
    Changed,
    /// The same, while something of capy's ran in the background
    ChangedWhile(String),
    /// Git changed it since, for this branch
    ByGit(String),
    /// Its text is older than the command, so that only brought it here
    Came,
    /// It has text that isn't capy's, which was in this file
    TextFrom(FilePath),
    NoCopy(NoCopy),
    /// The step has no end
    Interrupted,
    /// The contents that it needs aren't there any more
    RecordGone,
    /// A folder, or something that was there first
    InTheWay,
    Failed(String),
}

impl Why {
    /// For the user
    pub fn text(&self, root: &Path) -> String {
        match self {
            Why::Changed => "you changed it too".into(),
            Why::ChangedWhile(ran) => format!("changed while {ran} ran"),
            Why::ByGit(branch) => format!("git moved it to {branch}"),
            Why::Came => "it is older than the command".into(),
            Why::TextFrom(path) => format!("has text of yours from {}", path.shown(root)),
            Why::NoCopy(NoCopy::Large) => "over 10 MB".into(),
            Why::NoCopy(NoCopy::Unreadable) => "can't be read".into(),
            Why::NoCopy(NoCopy::Ignored) => "git ignored it, so capy has no copy".into(),
            Why::NoCopy(NoCopy::Special) => "it isn't an ordinary file".into(),
            Why::Interrupted => "capy stopped while it was changed".into(),
            Why::RecordGone => "its record is gone".into(),
            Why::InTheWay => "something else is in its place".into(),
            Why::Failed(error) => error.clone(),
        }
    }
}

#[cfg(test)]
pub use store::tests as store_tests;
