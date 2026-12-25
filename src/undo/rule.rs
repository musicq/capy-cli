//! Which files go back. A function of the steps and of the files as they are now, without a disk
//! (docs/design/undo.md, section 2)

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use super::contents::Piece;
use super::{FilePath, Outside, State, Step, Why};

/// What the rule has to know about files
pub trait Files {
    /// What is there now
    fn now(&mut self, path: &FilePath) -> Option<State>;
    /// The lines of a content. None if it isn't there any more
    fn pieces(&mut self, id: &str) -> Option<Rc<HashSet<Piece>>>;
}

/// A file that goes back
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Back {
    pub path: FilePath,
    pub from: Option<State>,
    pub to: Option<State>,
    /// The rights it had
    pub mode: Option<u32>,
    /// The last command that changed it
    pub ran: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    pub back: Vec<Back>,
    pub stay: Vec<(FilePath, Why)>,
}

/// What the steps did to one file, together
struct Chain {
    first: Option<State>,
    mode: Option<u32>,
    last: Option<State>,
    /// Somebody else changed it in between
    broken: bool,
    /// That was in the last moment of a step, so it is in the record as if capy had done it
    theirs: bool,
    open: bool,
    ran: Option<String>,
    /// Git changed it for this branch, after capy
    by_git: Option<String>,
    came: bool,
}

/// Which files go back when these steps are taken back, and which stay
pub fn plan(steps: &[Step], files: &mut impl Files) -> Plan {
    plan_without(steps, files, &[])
}

/// The same when these stay in any case
pub fn plan_without(steps: &[Step], files: &mut impl Files, stay: &[(FilePath, Why)]) -> Plan {
    let mut plan = simple(steps, files);
    for (path, why) in stay {
        plan.back.retain(|back| back.path != *path);
        plan.stay.retain(|(known, _)| known != path);
        plan.stay.push((path.clone(), why.clone()));
    }
    keep_what_would_vanish(steps, files, &mut plan);
    plan
}

/// By the files' states alone: those that nobody else changed since the first step go back to before it
pub fn simple(steps: &[Step], files: &mut impl Files) -> Plan {
    let mut chains: BTreeMap<&FilePath, Chain> = BTreeMap::new();
    let mut outside: BTreeMap<&FilePath, (&Outside, &Option<State>)> = BTreeMap::new();
    for step in steps {
        for change in &step.files {
            if let Some(what) = &step.outside {
                let known = outside
                    .entry(&change.path)
                    .or_insert((what, &change.before));
                if what.named {
                    known.0 = what;
                }
                continue;
            }
            let is_new = !chains.contains_key(&change.path);
            let chain = chains.entry(&change.path).or_insert_with(|| Chain {
                first: change.before.clone(),
                mode: change.mode,
                last: change.before.clone(),
                broken: false,
                theirs: false,
                open: false,
                ran: None,
                by_git: None,
                came: false,
            });
            if change.by_git && !step.open {
                // Whatever was before is in a commit, and this is where the file begins now
                chain.by_git = step.branch.clone().filter(|_| !is_new);
                chain.first = change.after.clone();
                chain.last = change.after.clone();
                (chain.mode, chain.ran) = (None, None);
                (chain.broken, chain.theirs, chain.came) = (false, false, false);
                continue;
            }
            chain.broken |= chain.last != change.before || change.theirs;
            chain.theirs |= change.theirs;
            chain.open |= step.open;
            chain.came |= change.came;
            if !step.open {
                chain.last = change.after.clone();
            }
            if step.ran.is_some() {
                chain.ran = step.ran.clone();
            }
        }
    }
    let mut plan = Plan::default();
    for (path, chain) in chains {
        let now = files.now(path);
        let meanwhile = outside.remove(path);
        if now == chain.first {
            // Capy's edit is gone from here, but maybe not from the branch it was on
            if let Some(branch) = chain.by_git.filter(|_| chain.last == chain.first) {
                plan.stay.push((path.clone(), Why::ByGit(branch)));
            } else if chain.theirs {
                // What the user had made of it was taken away again, by capy. It should be said
                plan.stay.push((path.clone(), Why::Changed));
            }
            continue;
        }
        let no_copy = [&chain.first, &now]
            .into_iter()
            .find_map(|state| match state {
                Some(State::Other { why, .. }) => Some(*why),
                _ => None,
            });
        let mut missing = |state: &Option<State>| {
            let id = state.as_ref().and_then(State::id);
            id.is_some_and(|id| files.pieces(id).is_none())
        };
        let why = if chain.open {
            Why::Interrupted
        } else if chain.broken || now != chain.last {
            match meanwhile {
                Some((what, _)) => Why::ChangedWhile(what.ran.clone()),
                None => Why::Changed,
            }
        } else if chain.came {
            Why::Came
        } else if let Some(why) = no_copy {
            Why::NoCopy(why)
        } else if missing(&chain.first) || missing(&now) {
            Why::RecordGone
        } else {
            plan.back.push(Back {
                path: path.clone(),
                from: now,
                to: chain.first,
                mode: chain.mode,
                ran: chain.ran,
            });
            continue;
        };
        plan.stay.push((path.clone(), why));
    }
    // What no step of capy's touched stays in any case. But the user stops what changed it, and should know
    for (path, (what, before)) in outside {
        if what.named && files.now(path) != *before {
            let why = Why::ChangedWhile(what.ran.clone());
            plan.stay.push((path.clone(), why));
        }
    }
    plan.stay.sort_by(|a, b| a.0.cmp(&b.0));
    plan
}

/// Text that isn't capy's may be in a file that is capy's, after a rename. If it would be nowhere afterwards, the file
/// that has it stays
fn keep_what_would_vanish(steps: &[Step], files: &mut impl Files, plan: &mut Plan) {
    if plan.back.is_empty() {
        return;
    }
    let foreign = Foreign::of(steps, files);
    loop {
        // Only what is in files that capy knows. It could be in another one too, but then nothing is lost by staying
        let mut have: HashSet<Piece> = HashSet::new();
        let ends = plan.back.iter().map(|back| back.to.clone());
        let ends: Vec<Option<State>> = ends.collect();
        let stay: Vec<Option<State>> = plan.stay.iter().map(|(path, _)| files.now(path)).collect();
        let read = steps.iter().filter_map(|step| step.read.as_ref()).flatten();
        let read: BTreeSet<&FilePath> = read.map(|(path, _)| path).collect();
        let goes: HashSet<&FilePath> = plan.back.iter().map(|back| &back.path).collect();
        let read = read.into_iter().filter(|path| !goes.contains(path));
        let read: Vec<Option<State>> = read.map(|path| files.now(path)).collect();
        for state in ends.iter().chain(&stay).chain(&read).flatten() {
            if let Some(pieces) = state.id().and_then(|id| files.pieces(id)) {
                have.extend(pieces.iter());
            }
        }
        let mut stays = Vec::new();
        plan.back.retain(|back| {
            let id = back.from.as_ref().and_then(State::id);
            let Some(pieces) = id.and_then(|id| files.pieces(id)) else {
                return true;
            };
            let gone = pieces.iter().filter(|piece| !have.contains(piece));
            let gone: Vec<&Piece> = gone.collect();
            let lost = gone.iter().filter_map(|piece| foreign.source(piece));
            // The same answer each time
            let why = match lost.min() {
                Some(source) if *source == back.path => Why::Changed,
                Some(source) => Why::TextFrom(source.clone()),
                None if !gone.is_empty() && foreign.unseen.contains(&back.path) => Why::RecordGone,
                None => return true,
            };
            stays.push((back.path.clone(), why));
            false
        });
        if stays.is_empty() {
            return;
        }
        plan.stay.append(&mut stays);
        plan.stay.sort_by(|a, b| a.0.cmp(&b.0));
    }
}

/// The text that isn't capy's, and in which file it was
struct Foreign {
    pieces: HashMap<Piece, FilePath>,
    /// A content is missing or was never known, so anything could be from this file
    unknown: Option<FilePath>,
    /// Files that a command changed of which nobody knows what it read
    unseen: HashSet<FilePath>,
}

impl Foreign {
    /// What a file held before capy's first step, what came in between the steps, and what came from other folders
    fn of(steps: &[Step], files: &mut impl Files) -> Self {
        let mut foreign = Foreign {
            pieces: HashMap::new(),
            unknown: None,
            unseen: HashSet::new(),
        };
        // What git changed is in commits
        let changes = steps.iter().flat_map(|step| &step.files);
        let by_git = changes.filter(|change| change.by_git);
        let by_git: HashSet<&FilePath> = by_git.map(|change| &change.path).collect();
        let mut last: HashMap<&FilePath, &Option<State>> = HashMap::new();
        let capys = steps.iter().filter(|step| step.outside.is_none());
        for step in capys {
            if step.read.is_none() {
                let made = step.files.iter().map(|change| change.path.clone());
                foreign.unseen.extend(made);
            }
            for (path, state) in step.read.iter().flatten() {
                // Not what capy had made of it before
                let known = last.get(path).copied().and_then(Option::as_ref);
                if known == Some(state) || by_git.contains(path) {
                    continue;
                }
                foreign.add_new(state, known, path, files);
            }
            foreign.of_step(step, &mut last, files);
        }
        foreign
    }

    /// The text in this state that wasn't in the one before
    fn add_new(
        &mut self,
        state: &State,
        known: Option<&State>,
        path: &FilePath,
        files: &mut impl Files,
    ) {
        let Some(pieces) = state.id().and_then(|id| files.pieces(id)) else {
            return self.is_unknown(path);
        };
        let own = known.and_then(State::id).and_then(|id| files.pieces(id));
        self.add(pieces.difference(&own.unwrap_or_default()), path);
    }

    fn of_step<'a>(
        &mut self,
        step: &'a Step,
        last: &mut HashMap<&'a FilePath, &'a Option<State>>,
        files: &mut impl Files,
    ) {
        for change in &step.files {
            let known = last.insert(&change.path, &change.after);
            // From a commit into a commit
            if change.by_git {
                continue;
            }
            if (change.came || change.theirs)
                && let Some(id) = change.after.as_ref().and_then(State::id)
            {
                match files.pieces(id) {
                    Some(pieces) => self.add(pieces.iter(), &change.path),
                    None => self.is_unknown(&change.path),
                }
            }
            let Some(before) = &change.before else {
                continue;
            };
            if known.is_some_and(|known| known.as_ref() == Some(before)) {
                continue;
            }
            // It may have gone into another file, unless it is still there
            if before.id().is_none() && still_there(before, files.now(&change.path)) {
                continue;
            }
            self.add_new(before, known.and_then(Option::as_ref), &change.path, files);
        }
    }

    fn add<'a>(&mut self, pieces: impl Iterator<Item = &'a Piece>, from: &FilePath) {
        for piece in pieces {
            let source = self.pieces.entry(*piece);
            source.or_insert_with(|| from.clone());
        }
    }

    fn is_unknown(&mut self, from: &FilePath) {
        self.unknown.get_or_insert(from.clone());
    }

    fn source(&self, piece: &Piece) -> Option<&FilePath> {
        self.pieces.get(piece).or(self.unknown.as_ref())
    }
}

/// A file that capy has no copy of: nothing of it went away as far as its size says
fn still_there(before: &State, now: Option<State>) -> bool {
    match (before, now) {
        (State::Other { size, .. }, Some(State::Other { size: now, .. })) => now >= *size,
        _ => false,
    }
}

#[cfg(test)]
#[path = "rule_tests.rs"]
pub mod tests;
