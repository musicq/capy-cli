//! `/diff`: what the files were before some steps, against what they are now (docs/design/production.md, section 7).
//!
//! Unlike the numbers under a turn (changes.rs) this is about the files, and not about who changed them: what the user
//! did to a file of capy's since is in it too, as in `git diff`.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use similar::DiffOp;

use super::changes::{compare, is_binary, lines};
use super::contents::Contents;
use super::{FilePath, NoCopy, State, Step, disk};

/// Lines around a change
const AROUND: usize = 3;
/// A file with more changed lines is only named
const MAX_LINES: u64 = 2_000;
/// All lines together. A file that doesn't fit any more is only named
const ROOM: Room = Room {
    bytes: 1 << 20,
    // The page keeps each in memory with its styles
    lines: 20_000,
};
/// More files aren't even named
const MAX_FILES: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffFile {
    /// Relative to the project if it is in it
    pub path: String,
    pub how: Now,
    #[serde(default)]
    pub added: u64,
    #[serde(default)]
    pub removed: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hunks: Vec<Hunk>,
    /// Why there are no lines, for the user
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Now {
    New,
    Deleted,
    /// Also what a newer capy may add
    #[serde(other)]
    Changed,
}

/// Changes that are close together, with the lines around them
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hunk {
    /// The number of its first line, before and now. From 1
    pub before: usize,
    pub now: usize,
    /// As in a patch: each begins with a space, `+` or `-`. One with `\` says that the line before it has no end
    pub lines: Vec<String>,
}

/// How much text there may still be
#[derive(Clone, Copy)]
struct Room {
    bytes: usize,
    lines: usize,
}

impl Room {
    /// Without this line. None: it doesn't fit
    fn without(self, line: &[u8]) -> Option<Self> {
        Some(Self {
            bytes: self.bytes.checked_sub(line.len())?,
            lines: self.lines.checked_sub(1)?,
        })
    }
}

/// The files that are another way now than before these steps, and how many more there are
pub fn diff(
    steps: &[Step],
    contents: &Contents,
    root: &Path,
    until: Instant,
) -> (Vec<DiffFile>, usize) {
    let mut files = Vec::new();
    let mut more = 0;
    let mut room = ROOM;
    for (path, before) in before(steps) {
        let named = |how, note: &str| DiffFile {
            path: path.shown(root),
            how,
            added: 0,
            removed: 0,
            hunks: Vec::new(),
            note: Some(note.to_string()).filter(|note| !note.is_empty()),
        };
        if Instant::now() >= until {
            match files.len() < MAX_FILES {
                true => files.push(named(Now::Changed, TOO_LONG)),
                false => more += 1,
            }
            continue;
        }
        let found = disk::look(path);
        let now = found.as_ref().map(|found| &found.state);
        if now == before {
            continue;
        }
        if files.len() >= MAX_FILES {
            more += 1;
            continue;
        }
        let how = match (before, now) {
            (None, _) => Now::New,
            (_, None) => Now::Deleted,
            _ => Now::Changed,
        };
        let is_same = before.and_then(State::id) == now.and_then(State::id);
        let known = is_same.then(|| rights(before, now)).flatten();
        let known = known.or_else(|| no_copy(before)).or_else(|| no_copy(now));
        if let Some(note) = known {
            files.push(named(how, note));
            continue;
        }
        let old = match before.and_then(State::id) {
            Some(id) => contents.get(id),
            None => Ok(Vec::new()),
        };
        let Ok(old) = old else {
            files.push(named(how, "capy's copy of it is gone"));
            continue;
        };
        let new = found.map(|found| found.content).unwrap_or_default();
        files.push(match compared(&old, &new, until, &mut room) {
            Ok((added, removed, hunks)) => DiffFile {
                added,
                removed,
                hunks,
                ..named(how, "")
            },
            Err((added, removed, note)) => DiffFile {
                added,
                removed,
                ..named(how, note)
            },
        });
    }
    (files, more)
}

const TOO_LONG: &str = "comparing it takes too long";

/// What each file was. Git's changes don't count: whoever goes to another branch knows that the files are others
fn before(steps: &[Step]) -> BTreeMap<&FilePath, Option<&State>> {
    let mut before = BTreeMap::new();
    let changes = steps.iter().flat_map(|step| &step.files);
    for change in changes.filter(|change| !change.by_git) {
        before.entry(&change.path).or_insert(change.before.as_ref());
    }
    before
}

/// The content is the same, so it is something else
fn rights(before: Option<&State>, now: Option<&State>) -> Option<&'static str> {
    match (before?, now?) {
        (State::File { x: false, .. }, State::File { x: true, .. }) => Some("can be executed now"),
        (State::File { x: true, .. }, State::File { x: false, .. }) => {
            Some("can't be executed any more")
        }
        _ => None,
    }
}

fn no_copy(state: Option<&State>) -> Option<&'static str> {
    let Some(State::Other { why, .. }) = state else {
        return None;
    };
    Some(match why {
        NoCopy::Large => "too large to compare",
        NoCopy::Special => "not a file with lines",
        NoCopy::Ignored => "git ignored it, so capy has no copy",
        NoCopy::Unreadable => "capy can't read it",
    })
}

type Compared = Result<(u64, u64, Vec<Hunk>), (u64, u64, &'static str)>;

fn compared(old: &[u8], new: &[u8], until: Instant, room: &mut Room) -> Compared {
    if is_binary(old) || is_binary(new) {
        return Err((0, 0, "not text"));
    }
    let (old, new) = (lines(old), lines(new));
    let ops = compare(&old, &new, until).ok_or((0, 0, TOO_LONG))?;
    let (mut added, mut removed) = (0, 0);
    for op in ops.iter().filter(|op| !matches!(op, DiffOp::Equal { .. })) {
        added += op.new_range().len() as u64;
        removed += op.old_range().len() as u64;
    }
    if added + removed > MAX_LINES {
        return Err((added, removed, "too many lines to show"));
    }
    let mut hunks = Vec::new();
    let mut left = *room;
    for group in similar::group_diff_ops(ops, AROUND) {
        let Some(first) = group.first() else {
            continue;
        };
        let mut hunk = Hunk {
            before: first.old_range().start + 1,
            now: first.new_range().start + 1,
            lines: Vec::new(),
        };
        for op in &group {
            let (gone, come) = (&old[op.old_range()], &new[op.new_range()]);
            let parts = match op {
                DiffOp::Equal { .. } => [(' ', come), (' ', &[][..])],
                _ => [('-', gone), ('+', come)],
            };
            for (sign, lines) in parts {
                for line in lines {
                    let too_much = (added, removed, "too much text to show");
                    left = left.without(line).ok_or(too_much)?;
                    let text = String::from_utf8_lossy(line);
                    let whole = text.strip_suffix('\n');
                    hunk.lines.push(format!("{sign}{}", whole.unwrap_or(&text)));
                    if whole.is_none() {
                        hunk.lines.push("\\ No newline at end of file".into());
                    }
                }
            }
        }
        hunks.push(hunk);
    }
    *room = left;
    Ok((added, removed, hunks))
}

#[cfg(test)]
#[path = "diff_tests.rs"]
mod tests;
