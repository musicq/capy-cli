//! What capy's steps changed, counted in lines (docs/design/production.md, section 7).
//!
//! A step says what each file was before and after it. What the user, git or a background task did between them isn't
//! capy's, so a file is counted in stretches: as long as each step finds what the one before it left.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use similar::{Algorithm, DiffOp};

use super::contents::Contents;
use super::{Change, FilePath, State, Step};

/// The longest that comparing one file may take. Then it is counted without lines
const EACH: Duration = Duration::from_millis(200);

/// What a turn did
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Count {
    pub files: usize,
    pub added: u64,
    pub removed: u64,
}

/// From one state of a file to another. Never the same twice
type Stretch = (Option<State>, Option<State>);

/// Whether capy did this. The rest is the user's, git's, or only came to its place
pub fn is_own(step: &Step, change: &Change) -> bool {
    step.outside.is_none() && !step.open && !change.by_git && !change.came && !change.theirs
}

/// What capy did to each file. One that is again what it was isn't here
fn stretches(steps: &[Step]) -> BTreeMap<&FilePath, Vec<Stretch>> {
    let mut files: BTreeMap<&FilePath, Vec<Stretch>> = BTreeMap::new();
    let mut goes_on: BTreeMap<&FilePath, bool> = BTreeMap::new();
    for step in steps {
        for change in &step.files {
            let own = is_own(step, change);
            let follows = goes_on.insert(&change.path, own) == Some(true);
            if !own {
                continue;
            }
            let of = files.entry(&change.path).or_default();
            match of.last_mut().filter(|_| follows) {
                Some((_, last)) if *last == change.before => *last = change.after.clone(),
                _ => of.push((change.before.clone(), change.after.clone())),
            }
        }
    }
    for of in files.values_mut() {
        of.retain(|(from, to)| from != to);
    }
    files.retain(|_, of| !of.is_empty());
    files
}

/// Whether capy changed something that isn't again as it was
pub fn changed(steps: &[Step]) -> bool {
    // With so many files nobody has to look into the list
    let has_more = |step: &Step| step.more.is_some() && !step.open && step.outside.is_none();
    steps.iter().any(has_more) || !stretches(steps).is_empty()
}

/// Whether capy changed or removed files in this step that were there before it. New ones don't count
pub fn changed_older(step: &Step) -> bool {
    let is_older = |change: &Change| change.before.is_some() && is_own(step, change);
    step.files.iter().any(is_older)
}

/// None: it takes longer than until then
pub fn count(steps: &[Step], contents: &Contents, until: Instant) -> Option<Count> {
    let files = stretches(steps);
    let mut count = Count {
        files: files.len(),
        ..Count::default()
    };
    for (from, to) in files.into_values().flatten() {
        if Instant::now() >= until {
            return None;
        }
        let text = |state: Option<State>| match state {
            Some(state) => contents.get(state.id()?).ok(),
            None => Some(Vec::new()),
        };
        if let (Some(from), Some(to)) = (text(from), text(to))
            && let Some((added, removed)) = lines_between(&from, &to, until)
        {
            count.added += added;
            count.removed += removed;
        }
    }
    Some(count)
}

/// How many lines were added and removed. None: it isn't text, or it takes too long
fn lines_between(from: &[u8], to: &[u8], until: Instant) -> Option<(u64, u64)> {
    if is_binary(from) || is_binary(to) {
        return None;
    }
    let ops = compare(&lines(from), &lines(to), until)?;
    let sum = |len: fn(&DiffOp) -> usize| {
        let changed = ops.iter().filter(|op| !matches!(op, DiffOp::Equal { .. }));
        changed.map(|op| len(op) as u64).sum()
    };
    Some((
        sum(|op| op.new_range().len()),
        sum(|op| op.old_range().len()),
    ))
}

/// As git sees it: there is a zero at the beginning
pub fn is_binary(content: &[u8]) -> bool {
    content.iter().take(8000).any(|b| *b == 0)
}

/// Each with its end, so that a last line without one is another line
pub fn lines(content: &[u8]) -> Vec<&[u8]> {
    content.split_inclusive(|b| *b == b'\n').collect()
}

/// What stays, goes and comes. None: it takes too long
pub fn compare(from: &[&[u8]], to: &[&[u8]], until: Instant) -> Option<Vec<DiffOp>> {
    let until = until.min(Instant::now() + EACH);
    let ops = similar::capture_diff_slices_deadline(Algorithm::Myers, from, to, Some(until));
    // After its time it gives up and says that all is new
    (Instant::now() < until).then_some(ops)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::super::rule::tests::Dice;
    use super::super::{NoCopy, Outside};
    use super::*;

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    struct Thread {
        _dir: tempfile::TempDir,
        contents: Contents,
        steps: Vec<Step>,
    }

    impl Thread {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                contents: Contents::new(dir.path().join("files")),
                _dir: dir,
                steps: Vec::new(),
            }
        }

        /// None: the file isn't there
        fn step(&mut self, path: &str, before: Option<&str>, after: Option<&str>) -> &mut Step {
            let state = |text: Option<&str>| {
                text.map(|text| State::File {
                    id: self.contents.keep(text.as_bytes()).unwrap(),
                    x: false,
                })
            };
            let change = Change {
                path: FilePath(path.into()),
                before: state(before),
                after: state(after),
                ..Change::default()
            };
            self.steps.push(Step {
                files: vec![change],
                ..Step::default()
            });
            self.steps.last_mut().unwrap()
        }

        fn count(&self) -> (usize, u64, u64) {
            let count = count(&self.steps, &self.contents, soon()).unwrap();
            (count.files, count.added, count.removed)
        }
    }

    #[test]
    fn a_file_counts_from_its_first_state_to_its_last() {
        let mut thread = Thread::new();
        thread.step("a", Some("1\n2\n"), Some("1\nx\n"));
        thread.step("new", None, Some("1\n2\n3"));
        thread.step("a", Some("1\nx\n"), Some("1\ny\nz\n"));
        assert_eq!(thread.count(), (2, 5, 1));
        // Gone again, and as it was
        thread.step("new", Some("1\n2\n3"), None);
        thread.step("a", Some("1\ny\nz\n"), Some("1\n2\n"));
        assert_eq!(thread.count(), (0, 0, 0));
    }

    #[test]
    fn what_others_did_doesnt_count() {
        let mut thread = Thread::new();
        thread.step("a", Some("1\n"), Some("1\n2\n"));
        // The user, whom no step has, and then capy
        thread.step("a", Some("1\n2\nmine\nmine\n"), Some("1\nmine\nmine\n"));
        assert_eq!(thread.count(), (1, 1, 1));
        for how in 0..5 {
            let mut thread = Thread::new();
            let step = thread.step("a", Some("1\n"), Some("1\n2\n"));
            match how {
                0 => step.files[0].by_git = true,
                1 => step.files[0].came = true,
                2 => step.files[0].theirs = true,
                3 => step.open = true,
                _ => {
                    let (ran, named) = (String::new(), false);
                    step.outside = Some(Outside { ran, named });
                }
            }
            assert_eq!(thread.count(), (0, 0, 0), "{how}");
            // What capy does after it is capy's
            thread.step("a", Some("1\n2\n"), Some("1\n2\n3\n"));
            assert_eq!(thread.count(), (1, 1, 0), "{how}");
        }
    }

    #[test]
    fn a_file_without_text_counts_without_lines() {
        let mut thread = Thread::new();
        thread.step("picture", Some("\0\n1\n"), Some("\0\n2\n"));
        thread.step("large", None, None).files[0].after = Some(State::Other {
            why: NoCopy::Large,
            size: 1 << 30,
            time: 0,
        });
        let lost = "00".repeat(20);
        thread.step("lost", None, None).files[0].after = Some(State::File { id: lost, x: false });
        let run = thread.step("run", Some("1\n"), Some("1\n"));
        if let Some(State::File { x, .. }) = &mut run.files[0].after {
            *x = true;
        }
        assert_eq!(thread.count(), (4, 0, 0));
        assert_eq!(count(&thread.steps, &thread.contents, Instant::now()), None);
    }

    /// Two very different large files would take for ever
    #[test]
    fn what_takes_too_long_has_no_lines() {
        let mut dice = Dice::new(1);
        let mut text = || {
            let lines = (0..200_000).map(|_| format!("{}\n", dice.below(1000)));
            lines.collect::<String>()
        };
        let (from, to) = (text(), text());
        let since = Instant::now();
        assert_eq!(lines_between(from.as_bytes(), to.as_bytes(), soon()), None);
        assert!(since.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_numbers_are_those_of_git() {
        let mut dice = Dice::new(7);
        let dir = tempfile::tempdir().unwrap();
        for _ in 0..60 {
            let words = 1 + dice.below(12);
            let size = dice.below(40);
            let mut lines: Vec<String> = (0..size).map(|_| dice.below(words).to_string()).collect();
            let text = |lines: &[String], ended: bool| {
                lines.join("\n") + if ended && !lines.is_empty() { "\n" } else { "" }
            };
            let from = text(&lines, dice.chance(80));
            for _ in 0..dice.below(12) {
                let at = dice.below(lines.len() + 1);
                match dice.below(3) {
                    0 if at < lines.len() => drop(lines.remove(at)),
                    1 if at < lines.len() => lines[at] = "x".into(),
                    _ => lines.insert(at, dice.below(words).to_string()),
                }
            }
            let to = text(&lines, dice.chance(80));
            std::fs::write(dir.path().join("a"), &from).unwrap();
            std::fs::write(dir.path().join("b"), &to).unwrap();
            let git = Command::new("git")
                .args(["diff", "--no-index", "--numstat", "--minimal", "a", "b"])
                .current_dir(dir.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            let said = String::from_utf8(git.stdout).unwrap();
            let mut said = said.split_whitespace().map(|n| n.parse().unwrap_or(0));
            let expected = (said.next().unwrap_or(0), said.next().unwrap_or(0));
            let found = lines_between(from.as_bytes(), to.as_bytes(), soon());
            assert_eq!(found, Some(expected), "{from:?} {to:?}");
        }
    }
}
