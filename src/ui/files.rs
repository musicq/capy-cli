//! The project's files, for `@` in the input box (file_popup.rs): finding them, and which of them match what is typed.
//!
//! A thread of its own looks through the folder and sends what it finds in pieces, so the list grows while it looks and
//! drawing never waits for a disk. Choosing among them happens on the drawing thread, with each key: 50,000 paths take it
//! two or three milliseconds (`a_key_is_quick_with_all_the_files_there_can_be`).

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use ignore::WalkBuilder;
use tokio::sync::Notify;

use crate::sandbox;

/// More aren't looked for
pub const MOST: usize = 50_000;
/// So many are sent at once, or those found in this time
const PIECE: usize = 2_000;
const PIECE_TIME: Duration = Duration::from_millis(50);
/// A list this old is made again when the next `@` is typed
const OLD: Duration = Duration::from_secs(3);
/// The most rows. Who doesn't find it among these types another letter
const ROWS: usize = 100;

/// One file or folder
struct Entry {
    /// From the project's folder on, a folder with "/" at its end
    path: Box<str>,
    /// The same in lower case, if that is something else
    lower: Option<Box<str>>,
    /// Where its name begins
    name: usize,
    /// Which characters are in it, see [`letters`]
    letters: u64,
}

impl Entry {
    fn new(path: String) -> Self {
        let lower = lower(&path);
        let whole = path.strip_suffix('/').unwrap_or(&path);
        Self {
            name: whole.rfind('/').map_or(0, |slash| slash + 1),
            letters: letters(lower.as_bytes()),
            lower: (lower != path).then(|| lower.into()),
            path: path.into(),
        }
    }
}

/// In lower case, but as long as before: places in the one are places in the other. A few characters that would change
/// their length stay
fn lower(text: &str) -> String {
    let small = |c: char| {
        let mut lower = c.to_lowercase();
        let one = lower.next().filter(|one| one.len_utf8() == c.len_utf8());
        one.filter(|_| lower.next().is_none()).unwrap_or(c)
    };
    text.chars().map(small).collect()
}

/// A bit for each character, whatever its case. A path without all of the bits of what is typed can't match, and most
/// paths go that way
fn letters(text: &[u8]) -> u64 {
    text.iter().fold(0, |all, b| {
        let bit = match b.to_ascii_lowercase() {
            letter @ b'a'..=b'z' => letter - b'a',
            digit @ b'0'..=b'9' => 26 + digit - b'0',
            other => 36 + other % 28,
        };
        all | 1 << bit
    })
}

/// A row of the list
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub path: String,
    /// The parts that match what is typed, in bytes
    pub hits: Vec<Range<usize>>,
}

#[derive(Default)]
pub struct Files {
    root: PathBuf,
    entries: Vec<Entry>,
    /// The list is complete since then
    since: Option<Instant>,
    look: Option<Look>,
    /// Another number whenever there are other entries
    pub version: u64,
}

/// Somebody is looking
struct Look {
    pieces: Receiver<Vec<Entry>>,
    /// What came, while there is an older list to show
    found: Vec<Entry>,
}

impl Files {
    /// Look for the files in `root`, unless that was done just now. `news` is told when there is something to receive
    pub fn look(&mut self, root: &Path, news: &Arc<Notify>) {
        if self.root != root {
            *self = Self {
                root: root.to_path_buf(),
                version: self.version + 1,
                ..Self::default()
            };
        }
        if self.look.is_some() || self.since.is_some_and(|since| since.elapsed() < OLD) {
            return;
        }
        let (sender, pieces) = channel();
        let (root, news) = (root.to_path_buf(), news.clone());
        // Not one of tokio's: quitting would wait for it
        let look = move || {
            find(&root, &sender, &news);
            // The end of the pieces is news as well
            drop(sender);
            news.notify_one();
        };
        // If there is no thread for it, the sender is gone and the list stays empty
        let _ = std::thread::Builder::new().name("files".into()).spawn(look);
        self.look = Some(Look {
            pieces,
            found: Vec::new(),
        });
    }

    /// Take in what was found. Returns whether there is something new to show
    pub fn receive(&mut self) -> bool {
        let Some(look) = &mut self.look else {
            return false;
        };
        // An older list stays until the new one is complete
        let entries = match self.since {
            Some(_) => &mut look.found,
            None => &mut self.entries,
        };
        let before = entries.len();
        let ended = loop {
            match look.pieces.try_recv() {
                Ok(piece) => entries.extend(piece),
                Err(TryRecvError::Empty) => break false,
                Err(TryRecvError::Disconnected) => break true,
            }
        };
        let mut changed = self.since.is_none() && entries.len() != before;
        if ended {
            if self.since.replace(Instant::now()).is_some() {
                self.entries = std::mem::take(&mut look.found);
            }
            self.look = None;
            changed = true;
        }
        self.version += u64::from(changed);
        changed
    }

    /// Whether the list isn't complete yet
    pub fn is_looking(&self) -> bool {
        self.since.is_none() && self.look.is_some()
    }

    /// Whether there are more files than the list has
    pub fn is_cut(&self) -> bool {
        self.entries.len() >= MOST
    }

    /// The rows for what is typed, the best first. With nothing typed: those of `recent`, then the top of the project
    pub fn rows(&self, typed: &str, recent: &[String]) -> Vec<Row> {
        if typed.is_empty() {
            return self.top(recent);
        }
        let exact = typed.chars().any(char::is_uppercase);
        let needle = match exact {
            true => typed.to_string(),
            false => lower(typed),
        };
        let needle = needle.as_bytes();
        let wanted = letters(needle);
        let mut best: Vec<(Rank, &Entry)> = Vec::new();
        for entry in &self.entries {
            if entry.letters & wanted != wanted {
                continue;
            }
            if let Some(rank) = rank(entry, text(entry, exact), needle) {
                best.push((rank, entry));
            }
        }
        let order = |a: &(Rank, &Entry), b: &(Rank, &Entry)| {
            a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path))
        };
        if best.len() > ROWS {
            best.select_nth_unstable_by(ROWS, order);
            best.truncate(ROWS);
        }
        best.sort_unstable_by(order);
        let row = |(_, entry): (Rank, &Entry)| Row {
            path: entry.path.to_string(),
            hits: hits(entry, text(entry, exact), needle),
        };
        best.into_iter().map(row).collect()
    }

    fn top(&self, recent: &[String]) -> Vec<Row> {
        // While it looks nobody knows whether they are still there
        let is_there = |path: &&String| {
            self.is_looking() || self.entries.iter().any(|entry| *entry.path == ***path)
        };
        let mut rows: Vec<&str> = recent.iter().filter(is_there).map(String::as_str).collect();
        let known = rows.len();
        let top = self.entries.iter().filter(|entry| entry.name == 0);
        let top = top.map(|entry| &*entry.path);
        rows.extend(top.filter(|path| recent.iter().all(|known| known != path)));
        // What begins with a dot is rarely meant
        rows[known..].sort_unstable_by_key(|path| (path.starts_with('.'), *path));
        rows.truncate(ROWS);
        let row = |path: &str| Row {
            path: path.to_string(),
            hits: Vec::new(),
        };
        rows.into_iter().map(row).collect()
    }

    /// A list that is complete, for tests
    #[cfg(test)]
    pub fn of(paths: impl IntoIterator<Item = String>) -> Self {
        Self {
            entries: paths.into_iter().map(Entry::new).collect(),
            since: Some(Instant::now()),
            ..Self::default()
        }
    }
}

/// What is searched
fn text(entry: &Entry, exact: bool) -> &[u8] {
    match (&entry.lower, exact) {
        (Some(lower), false) => lower.as_bytes(),
        _ => entry.path.as_bytes(),
    }
}

/// How good a match is. The smallest is the best: tuples compare from the first field on
type Rank = (Kind, usize, usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    /// The name begins with it
    Name,
    /// A word in the name does
    WordInName,
    InName,
    WordInPath,
    InPath,
    /// All of its characters are there in this order, in so many pieces
    Pieces,
}

/// None: it doesn't match
fn rank(entry: &Entry, hay: &[u8], needle: &[u8]) -> Option<Rank> {
    // Whatever has it in one piece has it in pieces, so this sorts out most of them
    let part = tightest(hay, needle)?;
    if let Some((kind, _)) = whole(entry, hay, needle) {
        return Some((kind, 0, hay.len()));
    }
    // Half of another character isn't a match
    if !needle.is_ascii() {
        return None;
    }
    // A piece that begins a word was more likely meant
    let mut count = 0;
    each_piece(&hay[part.clone()], needle, |piece| {
        count += 1 + usize::from(!begins_word(entry, part.start + piece.start));
    });
    Some((Kind::Pieces, count, hay.len()))
}

/// Where it is in one piece, the best place of all
fn whole(entry: &Entry, hay: &[u8], needle: &[u8]) -> Option<(Kind, usize)> {
    let first = needle[0];
    let mut best = None;
    let last = hay.len().checked_sub(needle.len())?;
    for at in 0..=last {
        if hay[at] != first || !hay[at..].starts_with(needle) {
            continue;
        }
        let kind = match (at >= entry.name, begins_word(entry, at)) {
            (true, _) if at == entry.name => Kind::Name,
            (true, true) => Kind::WordInName,
            (true, false) => Kind::InName,
            (false, true) => Kind::WordInPath,
            (false, false) => Kind::InPath,
        };
        // Of two equal ones the later, which is nearer to the name
        if best.is_none_or(|(known, _)| kind <= known) {
            best = Some((kind, at));
        }
    }
    best
}

/// After anything that isn't a letter or digit, and at a capital after a small letter
fn begins_word(entry: &Entry, at: usize) -> bool {
    let path = entry.path.as_bytes();
    let Some(before) = at.checked_sub(1).map(|before| path[before]) else {
        return true;
    };
    before.is_ascii() && !before.is_ascii_alphanumeric()
        || path[at].is_ascii_uppercase() && before.is_ascii_lowercase()
}

/// The part from the first to the last character of `needle`, if they are all there in this order. It ends as early as
/// it can, and then begins as late as it can: `srcui` in `s/src/ui.rs` is `src/ui`
fn tightest(hay: &[u8], needle: &[u8]) -> Option<Range<usize>> {
    let mut end = 0;
    for wanted in needle {
        end += hay[end..].iter().position(|b| b == wanted)? + 1;
    }
    let mut start = end;
    for wanted in needle.iter().rev() {
        start = hay[..start].iter().rposition(|b| b == wanted)?;
    }
    Some(start..end)
}

/// The pieces of `needle` in a part that `tightest` found
fn each_piece(part: &[u8], needle: &[u8], mut found: impl FnMut(Range<usize>)) {
    // From the end, as `tightest` went last, so that this finds the same places
    let (mut at, mut left) = (part.len(), needle.len());
    while left > 0 {
        let Some(end) = part[..at].iter().rposition(|b| *b == needle[left - 1]) else {
            return;
        };
        let mut len = 1;
        while len < left && len <= end && part[end - len] == needle[left - 1 - len] {
            len += 1;
        }
        at = end + 1 - len;
        left -= len;
        found(at..end + 1);
    }
}

fn hits(entry: &Entry, hay: &[u8], needle: &[u8]) -> Vec<Range<usize>> {
    if let Some((_, at)) = whole(entry, hay, needle) {
        return std::iter::once(at..at + needle.len()).collect();
    }
    let Some(part) = tightest(hay, needle) else {
        return Vec::new();
    };
    let mut hits = Vec::new();
    each_piece(&hay[part.clone()], needle, |piece| {
        hits.push(part.start + piece.start..part.start + piece.end);
    });
    hits.sort_unstable_by_key(|hit| hit.start);
    hits
}

/// Look through the folder, in the thread of its own. Ends early when nobody wants to know any more
fn find(root: &Path, pieces: &Sender<Vec<Entry>>, news: &Notify) {
    let mut walk = WalkBuilder::new(root);
    walk.hidden(false)
        .filter_entry(|entry| !entry.file_name().eq_ignore_ascii_case(".git"));
    // All of somebody's files are no project, and macOS would ask whether capy may look into their pictures
    let home = std::env::home_dir().and_then(|home| home.canonicalize().ok());
    if home.is_some_and(|home| home.starts_with(root)) {
        walk.max_depth(Some(1));
    }
    let mut piece = Vec::new();
    let mut sent = Instant::now();
    let paths = walk.build().filter_map(|entry| {
        let entry = entry.ok()?;
        let path = entry.path().strip_prefix(root).ok()?.to_str()?;
        if path.is_empty() || path.contains(sandbox::is_odd) {
            return None;
        }
        let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
        Some(format!("{path}{}", if is_dir { "/" } else { "" }))
    });
    for path in paths.take(MOST) {
        piece.push(Entry::new(path));
        if piece.len() >= PIECE || sent.elapsed() >= PIECE_TIME {
            sent = Instant::now();
            if pieces.send(std::mem::take(&mut piece)).is_err() {
                return;
            }
            news.notify_one();
        }
    }
    let _ = pieces.send(piece);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: &[&str]) -> Files {
        Files::of(paths.iter().map(|path| path.to_string()))
    }

    fn found(files: &Files, typed: &str) -> Vec<String> {
        let rows = files.rows(typed, &[]);
        rows.into_iter().map(|row| row.path).collect()
    }

    /// Wait for all of a folder's files
    fn look(files: &mut Files, root: &Path) {
        let news = Arc::new(Notify::new());
        files.look(root, &news);
        let since = Instant::now();
        while files.look.is_some() {
            files.receive();
            assert!(since.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn the_name_comes_before_the_folder_and_the_beginning_of_a_word_before_its_middle() {
        let files = files(&[
            "docs/ui/notes.txt",
            "docs/build.txt",
            "src/fluid.rs",
            "src/my_ui.rs",
            "src/ui/input.rs",
            "src/ui.rs",
            "src/ui/",
            "fruit/a.txt",
            "u/i.txt",
        ]);
        assert_eq!(
            found(&files, "ui"),
            [
                // Its name, then a word in it, then anywhere in it
                "src/ui/",
                "src/ui.rs",
                "src/my_ui.rs",
                "src/fluid.rs",
                "docs/build.txt",
                // The same for its folder
                "src/ui/input.rs",
                "docs/ui/notes.txt",
                "fruit/a.txt",
                // In pieces
                "u/i.txt",
            ]
        );
        assert_eq!(found(&files, "src/ui")[..2], ["src/ui/", "src/ui.rs"]);
        assert!(found(&files, "uiq").is_empty());
    }

    #[test]
    fn letters_may_be_left_out_and_fewer_pieces_are_better() {
        let files = files(&["sorts/card/u/i.rs", "src/ui.rs", "src/ui/input.rs"]);
        assert_eq!(
            found(&files, "srcui"),
            ["src/ui.rs", "src/ui/input.rs", "sorts/card/u/i.rs"]
        );
        let row = files.rows("srcui", &[]).remove(0);
        assert_eq!(row.hits, [0..3, 4..6]);
        assert_eq!(files.rows("inp", &[])[0].hits.first(), Some(&(7..10)));
    }

    #[test]
    fn case_only_counts_when_a_capital_is_typed() {
        let files = files(&[
            "README.md",
            "src/readme.rs",
            "src/MyReader.kt",
            "Über.txt",
            "İx.txt",
        ]);
        assert_eq!(found(&files, "readme"), ["README.md", "src/readme.rs"]);
        assert_eq!(found(&files, "README"), ["README.md"]);
        // A capital begins a word
        assert_eq!(found(&files, "reader")[0], "src/MyReader.kt");
        assert_eq!(found(&files, "über"), ["Über.txt"]);
        assert_eq!(files.rows("x.t", &[])[0].hits.first(), Some(&(2..5)));
        assert!(found(&files, "ß").is_empty());
    }

    #[test]
    fn with_nothing_typed_it_is_what_the_thread_had_last_and_the_top_of_the_project() {
        let files = files(&["src/", "src/ui.rs", ".github/", "Cargo.toml", "a.txt"]);
        let recent = ["src/ui.rs", "gone.rs", "a.txt"].map(String::from);
        let rows = files.rows("", &recent).into_iter().map(|row| row.path);
        assert_eq!(
            rows.collect::<Vec<_>>(),
            ["src/ui.rs", "a.txt", "Cargo.toml", "src/", ".github/"]
        );
    }

    #[test]
    fn it_finds_what_git_does_not_ignore_and_hidden_files_and_follows_no_link() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for folder in [".git", ".github", "src", "target"] {
            std::fs::create_dir(root.join(folder)).unwrap();
        }
        for file in [
            ".git/config",
            ".github/ci.yml",
            "src/my file.rs",
            "src/odd\nname.rs",
            "src/odd\u{202e}name.rs",
            "target/out",
        ] {
            std::fs::write(root.join(file), "").unwrap();
        }
        std::fs::write(root.join(".gitignore"), "target\n").unwrap();
        std::os::unix::fs::symlink(root.join("src"), root.join("link")).unwrap();
        let mut files = Files::default();
        look(&mut files, &root);
        let mut all: Vec<&str> = files.entries.iter().map(|entry| &*entry.path).collect();
        all.sort_unstable();
        assert_eq!(
            all,
            [
                ".github/",
                ".github/ci.yml",
                ".gitignore",
                "link",
                "src/",
                "src/my file.rs"
            ]
        );
        // It was made just now, so it isn't made again
        files.look(&root, &Arc::default());
        assert!(files.look.is_none());
        // Later it is, and the old one stays until then
        files.since = Instant::now().checked_sub(OLD);
        std::fs::write(root.join("new.rs"), "").unwrap();
        files.look(&root, &Arc::default());
        assert!(!files.is_looking() && found(&files, "my").len() == 1);
        look(&mut files, &root);
        assert_eq!(found(&files, "new"), ["new.rs"]);
        // Another project's files have nothing to do with these
        files.look(&root.join("src"), &Arc::default());
        assert!(files.is_looking() && files.entries.is_empty());
    }

    /// The limit is for the program that people use. Without optimizations it takes ten times as long, so the test only
    /// notices something much worse. The numbers: `cargo test --release files:: -- --nocapture`
    #[test]
    fn a_key_is_quick_with_all_the_files_there_can_be() {
        let folders = [
            "src",
            "docs/design",
            "crates/parser/src",
            "web/components/Buttons",
        ];
        let paths = (0..MOST).map(|i| {
            let folder = folders[i % folders.len()];
            format!("{folder}/module_{}/file_{i}.rs", i % 97)
        });
        let files = Files::of(paths);
        let mut slowest = Duration::ZERO;
        for typed in [
            "",
            "s",
            "e",
            "file",
            "srcfile",
            "modfile99",
            "zzz",
            "Buttons",
        ] {
            let started = Instant::now();
            let rows = files.rows(typed, &[]);
            let took = started.elapsed();
            println!("{typed:?}: {} rows in {took:?}", rows.len());
            slowest = slowest.max(took);
        }
        let limit = if cfg!(debug_assertions) { 500 } else { 5 };
        // Other tests run at the same time
        assert!(slowest < Duration::from_millis(limit * 4), "{slowest:?}");
    }
}
