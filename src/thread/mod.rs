//! Threads on disk (design section 3): ids, the append-only journal and the store that lists, locks, opens and
//! prunes them.
//!
//! How the session uses it (`session.rs`):
//!
//! ```text
//! let store = ThreadStore::new(Home::from_env()?);            // .with_persist(false) for [threads] persist = false
//! let id = ThreadId::new();
//! let lock = store.lock(id)?;                                  // held for the session's whole life
//! // at the first user message (nothing is on disk before it):
//! let mut journal = store.create(&lock, ThreadStarted::new(id, &prompt, catalog.skills()))?;
//! journal.append(RecordBody::TurnStarted { turn, model, effort })?;   // write first, then emit the event
//! journal.user_message(turn, client_msg_id, shown, &content)?;
//! journal.assistant_message(turn, request, &reply)?;
//! journal.tool_result(turn, &result, None)?;
//! journal.append(RecordBody::TurnEnded { turn, outcome, error })?;  // fsync and meta.json happen here
//!
//! // resume: same lock, then
//! let opened = store.open(&lock)?;     // repairs a torn line or an unfinished turn, rebuilds the history
//! ```

pub mod command;
pub mod journal;
pub mod store;
#[cfg(test)]
mod tests;

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use journal::{ApprovalBy, Journal, Record, RecordBody, Synthetic, ThreadStarted, TurnOutcome};
pub use store::{Opened, ThreadLock, ThreadMeta, ThreadStore, ThreadSummary};

/// Hex digits of the short id shown in listings, the header and messages
const SHORT_LEN: usize = 12;

/// A thread's id: a UUIDv7, so ids sort by creation time. Written in the hyphenated lower-case form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ThreadId(Uuid);

impl ThreadId {
    /// A new id for the current time
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// The first 12 hex digits, as shown to the user: the whole millisecond timestamp of a UUIDv7. (The first 8
    /// are its top 32 bits, which change only every 65 seconds, so threads started within a minute shared them.)
    pub fn short(&self) -> String {
        self.0.simple().to_string()[..SHORT_LEN].to_string()
    }

    /// Does `prefix` (any case, hyphens optional) start this id?
    pub fn matches_prefix(&self, prefix: &str) -> bool {
        let prefix: String = prefix
            .chars()
            .filter(|c| *c != '-')
            .map(|c| c.to_ascii_lowercase())
            .collect();
        !prefix.is_empty() && self.0.simple().to_string().starts_with(&prefix)
    }
}

impl fmt::Display for ThreadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.hyphenated().fmt(f)
    }
}

impl FromStr for ThreadId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s).map(Self)
    }
}

/// What can go wrong with a thread on disk
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// Another process owns the thread (holds `run/<id>.lock`)
    Locked(ThreadId),
    /// No thread with this id or prefix
    NotFound(String),
    /// The prefix fits several threads
    Ambiguous(String, Vec<ThreadId>),
    /// The journal was written by a newer capy with a format this one doesn't know
    NewerFormat {
        found: u32,
        known: u32,
    },
    /// A complete line of the journal that is not a valid record; the thread is not opened rather than guessed at
    Corrupt {
        path: PathBuf,
        detail: String,
    },
    /// A record whose line would exceed the 8 MiB limit
    TooLarge {
        bytes: usize,
    },
    /// The thread already has a journal (create) or a lock for another thread was passed in
    Misuse(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => e.fmt(f),
            Error::Locked(id) => {
                write!(f, "thread {} is in use by another capy process", id.short())
            }
            Error::NotFound(what) => write!(f, "no thread {what}"),
            Error::Ambiguous(prefix, ids) => {
                // Whole ids: the short forms may be the very prefix that is ambiguous
                let ids: Vec<String> = ids.iter().map(ThreadId::to_string).collect();
                write!(f, "{prefix} fits several threads: {}", ids.join(", "))
            }
            Error::NewerFormat { found, known } => write!(
                f,
                "this thread was written by a newer capy (journal format {found}, this capy knows {known})"
            ),
            Error::Corrupt { path, detail } => write!(f, "{} is damaged: {detail}", path.display()),
            Error::TooLarge { bytes } => write!(
                f,
                "a record of {bytes} bytes is over the journal's {} MiB line limit",
                journal::MAX_LINE / (1024 * 1024)
            ),
            Error::Misuse(what) => f.write_str(what),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

/// The thread `-c` or `--resume ID` names. Ok(None): `-c` in a project without threads
pub fn pick(
    store: &ThreadStore,
    project_dir: &std::path::Path,
    id: Option<&str>,
) -> Result<Option<ThreadId>, Error> {
    match id {
        Some(prefix) => store.resolve(prefix).map(Some),
        None => Ok(store
            .list_project(project_dir)?
            .first()
            .map(|row| row.meta.id)),
    }
}

/// How long ago `then_ms` was, for listings: "just now", "5m ago", "3h ago", "12d ago"
pub fn ago(then_ms: u64, now_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(then_ms) / 1000;
    match seconds {
        0..60 => "just now".to_string(),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    }
}

/// Unix time in milliseconds
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod id_tests {
    use super::*;

    #[test]
    fn ids_are_v7_sortable_and_round_trip() {
        let a = ThreadId::new();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = ThreadId::new();
        assert!(a < b);
        assert_eq!(a.0.get_version_num(), 7);
        let text = a.to_string();
        assert_eq!(text.len(), 36);
        assert_eq!(text.parse::<ThreadId>().unwrap(), a);
        assert_eq!(a.short(), text[..8].to_string() + &text[9..13]);
        // Ids a millisecond apart already differ in their short form
        assert_ne!(a.short(), b.short());
        assert_eq!(serde_json::to_string(&a).unwrap(), format!("\"{text}\""));
        assert_eq!(
            serde_json::from_str::<ThreadId>(&format!("\"{text}\"")).unwrap(),
            a
        );
    }

    #[test]
    fn ago_reads_like_a_listing() {
        let now = 10_000_000_000;
        assert_eq!(ago(now, now), "just now");
        assert_eq!(ago(now - 59_000, now), "just now");
        assert_eq!(ago(now - 60_000, now), "1m ago");
        assert_eq!(ago(now - 3_599_000, now), "59m ago");
        assert_eq!(ago(now - 3_600_000, now), "1h ago");
        assert_eq!(ago(now - 86_400_000 * 3, now), "3d ago");
        // A clock that went backwards is "just now", not a panic
        assert_eq!(ago(now + 5_000, now), "just now");
    }

    #[test]
    fn prefixes_ignore_case_and_hyphens() {
        let id: ThreadId = "0193a5b2-7c3d-7e4f-8a9b-0c1d2e3f4a5b".parse().unwrap();
        assert!(id.matches_prefix("0193a5b2"));
        assert!(id.matches_prefix("0193A5B2-7C"));
        assert!(id.matches_prefix("0193a5b27c"));
        assert!(!id.matches_prefix("0193a5b3"));
        assert!(!id.matches_prefix(""));
        assert!(!id.matches_prefix("-"));
    }
}
