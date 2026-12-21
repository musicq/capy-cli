//! Threads on disk (design section 3): ids, the append-only journal and the store that lists, locks, opens and
//! prunes them.
//!
//! How the session uses it (not wired yet; phase 1b's second half):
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

// The thread store is a library for the session to use; nothing outside the tests calls it yet
#![allow(dead_code)]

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

// The API the session will use
#[allow(unused_imports)]
pub use journal::{ApprovalBy, Journal, Record, RecordBody, Synthetic, ThreadStarted, TurnOutcome};
#[allow(unused_imports)]
pub use store::{Opened, PruneReport, Repair, ThreadLock, ThreadMeta, ThreadStore, ThreadSummary};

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

    /// The first 8 hex digits, as shown to the user
    pub fn short(&self) -> String {
        self.0.simple().to_string()[..8].to_string()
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
                let ids: Vec<String> = ids.iter().map(ThreadId::short).collect();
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
        assert_eq!(a.short(), text[..8]);
        assert_eq!(serde_json::to_string(&a).unwrap(), format!("\"{text}\""));
        assert_eq!(
            serde_json::from_str::<ThreadId>(&format!("\"{text}\"")).unwrap(),
            a
        );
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
