//! Which files go back. A function of the steps and of the files as they are now, without a disk
//! (docs/design/undo.md, section 2)

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use super::contents::Piece;
use super::{FilePath, State, Step, Why};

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
    open: bool,
    ran: Option<String>,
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
fn simple(steps: &[Step], files: &mut impl Files) -> Plan {
    let mut chains: BTreeMap<&FilePath, Chain> = BTreeMap::new();
    for step in steps {
        for change in &step.files {
            let chain = chains.entry(&change.path).or_insert_with(|| Chain {
                first: change.before.clone(),
                mode: change.mode,
                last: change.before.clone(),
                broken: false,
                open: false,
                ran: None,
            });
            chain.broken |= chain.last != change.before;
            chain.open |= step.open;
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
        if now == chain.first {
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
            Why::Changed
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
        for state in ends.iter().chain(&stay).flatten() {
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
            let lost = gone.filter_map(|piece| foreign.source(piece));
            // The same answer each time
            let Some(source) = lost.min() else {
                return true;
            };
            let why = match *source == back.path {
                true => Why::Changed,
                false => Why::TextFrom(source.clone()),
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
}

impl Foreign {
    /// What a file held before capy's first step, and what came in between the steps
    fn of(steps: &[Step], files: &mut impl Files) -> Self {
        let mut foreign = Foreign {
            pieces: HashMap::new(),
            unknown: None,
        };
        let mut last: HashMap<&FilePath, &Option<State>> = HashMap::new();
        for change in steps.iter().flat_map(|step| &step.files) {
            let known = last.insert(&change.path, &change.after);
            let Some(before) = &change.before else {
                continue;
            };
            if known.is_some_and(|known| known.as_ref() == Some(before)) {
                continue;
            }
            let Some(id) = before.id() else {
                // It may have gone into another file, unless it is still there
                if !still_there(before, files.now(&change.path)) {
                    foreign.unknown.get_or_insert(change.path.clone());
                }
                continue;
            };
            let Some(pieces) = files.pieces(id) else {
                foreign.unknown.get_or_insert(change.path.clone());
                continue;
            };
            let own = known.and_then(Option::as_ref).and_then(State::id);
            let own = own.and_then(|id| files.pieces(id)).unwrap_or_default();
            for piece in pieces.difference(&own) {
                let source = foreign.pieces.entry(*piece);
                source.or_insert_with(|| change.path.clone());
            }
        }
        foreign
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
