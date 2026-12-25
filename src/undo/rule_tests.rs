//! The rule against random threads in memory. An independent log says what each line is, and what may not be lost

use std::collections::BTreeSet;

use super::*;
use crate::undo::{Change, contents};

/// Random numbers that are the same each time
pub struct Dice(u64);

impl Dice {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5851_f42d_4c95_7f2d)
    }

    fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    /// From 1 to n
    pub fn some(&mut self, n: usize) -> usize {
        self.below(n) + 1
    }

    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub fn pick<'a, T>(&mut self, of: &'a [T]) -> &'a T {
        &of[self.below(of.len())]
    }
}

/// Files as lines. Each line exists once, and its first letter says who wrote it: B before, H by hand, C capy
type World = BTreeMap<String, Vec<String>>;

struct Lines {
    world: World,
    contents: HashMap<String, Rc<HashSet<Piece>>>,
}

fn path(name: &str) -> FilePath {
    FilePath(format!("/p/{name}").into())
}

fn state(lines: &[String]) -> State {
    State::File {
        id: lines.join("+"),
        x: false,
    }
}

impl Lines {
    fn keep(&mut self, lines: &[String]) {
        let pieces = Rc::new(contents::pieces(lines.join("\n").as_bytes()));
        self.contents.insert(lines.join("+"), pieces);
    }
}

impl Files for Lines {
    fn now(&mut self, path: &FilePath) -> Option<State> {
        let name = path.0.file_name()?.to_str()?;
        self.world.get(name).map(|lines| state(lines))
    }

    fn pieces(&mut self, id: &str) -> Option<Rc<HashSet<Piece>>> {
        self.contents.get(id).cloned()
    }
}

struct Thread {
    dice: Dice,
    files: Lines,
    names: usize,
    steps: Vec<Step>,
    /// The files before each step
    before: Vec<World>,
    /// The first step of each turn, and the files at its start
    turns: Vec<(usize, World)>,
    /// What the user removed themselves
    removed: BTreeSet<String>,
}

fn written_by(who: char, world: &World) -> BTreeSet<String> {
    let lines = world.values().flatten();
    lines
        .filter(|line| line.starts_with(who))
        .cloned()
        .collect()
}

impl Thread {
    fn new(seed: u64) -> Self {
        let mut thread = Self {
            dice: Dice::new(seed),
            files: Lines {
                world: World::new(),
                contents: HashMap::new(),
            },
            names: 0,
            steps: Vec::new(),
            before: Vec::new(),
            turns: Vec::new(),
            removed: BTreeSet::new(),
        };
        for _ in 0..8 {
            let name = thread.name('f');
            let lines = (0..6).map(|_| thread.name('B')).collect();
            thread.files.world.insert(name, lines);
        }
        thread
    }

    fn name(&mut self, of: char) -> String {
        self.names += 1;
        format!("{of}{}", self.names)
    }

    fn edit(&mut self, who: char, times: usize) {
        for _ in 0..times {
            let names: Vec<String> = self.files.world.keys().cloned().collect();
            let what = self.dice.below(26);
            if names.len() < 4 || (12..15).contains(&what) {
                let name = self.name('n');
                let lines = (0..3).map(|_| self.name(who)).collect();
                self.files.world.insert(name, lines);
                continue;
            }
            let name = self.dice.pick(&names).clone();
            let other = self.dice.pick(&names).clone();
            let mut lines = self.files.world[&name].clone();
            let at = self.dice.below(lines.len() + 1);
            match what {
                0..8 => {
                    lines.insert(at, self.name(who));
                    self.files.world.insert(name, lines);
                }
                8..12 if at < lines.len() => {
                    lines[at] = self.name(who);
                    self.files.world.insert(name, lines);
                }
                15..18 => {
                    self.files.world.remove(&name);
                }
                18..21 => {
                    self.files.world.remove(&name);
                    let new = self.name('m');
                    self.files.world.insert(new, lines);
                }
                21..23 => {
                    let new = self.name('c');
                    self.files.world.insert(new, lines);
                }
                23 => {
                    self.files.world.remove(&name);
                    self.files.world.insert(other, lines);
                }
                // A part of one file goes to another one
                24.. if name != other => {
                    let rest = lines.split_off(at);
                    self.files.world.insert(name, lines);
                    let other = self.files.world.get_mut(&other).unwrap();
                    other.extend(rest);
                }
                _ => {}
            }
        }
    }

    fn by_hand(&mut self) {
        let before = self.files.world.clone();
        let times = self.dice.some(3);
        self.edit('H', times);
        let left = written_by('H', &self.files.world);
        let had = written_by('H', &before);
        self.removed.extend(had.difference(&left).cloned());
    }

    fn step(&mut self, change: impl FnOnce(&mut Self)) {
        let before = self.files.world.clone();
        change(self);
        let after = self.files.world.clone();
        let step = self.compare(&before, &after);
        self.steps.push(step);
        self.before.push(before);
    }

    fn compare(&mut self, before: &World, after: &World) -> Step {
        let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
        let mut files = Vec::new();
        for name in names {
            let (before, after) = (before.get(name), after.get(name));
            if before == after {
                continue;
            }
            for lines in [before, after].into_iter().flatten() {
                self.files.keep(lines);
            }
            files.push(Change {
                path: path(name),
                before: before.map(|lines| state(lines)),
                after: after.map(|lines| state(lines)),
                ..Change::default()
            });
        }
        Step {
            files,
            read: Some(Vec::new()),
            ..Step::default()
        }
    }

    fn put(&mut self, plan: &Plan) {
        for back in &plan.back {
            let name = back.path.0.file_name().unwrap().to_str().unwrap();
            match &back.to {
                None => self.files.world.remove(name),
                Some(to) => {
                    let lines = to.id().unwrap().split('+').filter(|line| !line.is_empty());
                    let lines = lines.map(str::to_string).collect();
                    self.files.world.insert(name.to_string(), lines)
                }
            };
        }
    }

    /// The files that are now, for the rule
    fn know_all(&mut self) {
        let world = self.files.world.clone();
        for lines in world.values() {
            self.files.keep(lines);
        }
    }

    fn undo(&mut self, turn: usize, rule: fn(&[Step], &mut Lines) -> Plan) {
        self.know_all();
        let first = self.turns[turn].0;
        let mut steps = self.steps[first..].to_vec();
        for (step, before) in steps.iter_mut().zip(&self.before[first..]) {
            let read = { before.iter() }
                .filter(|(name, lines)| self.files.world.get(*name) != Some(*lines));
            let read = read.map(|(name, lines)| {
                let content = Rc::new(contents::pieces(lines.join("\n").as_bytes()));
                self.files.contents.insert(lines.join("+"), content);
                (path(name), state(lines))
            });
            step.read = Some(read.collect());
        }
        let plan = rule(&steps, &mut self.files);
        self.step(|thread| thread.put(&plan));
        self.turns.truncate(turn);
    }
}

#[derive(Default, Debug)]
struct Sum {
    undos: usize,
    /// Threads in which an undo took a line of the user's
    lost: usize,
    /// In which the files were as at the start of the turn
    clean: usize,
    not_put_back: usize,
}

/// A thread with some turns, edits by hand in between, undos in the middle, and one at the end
fn run(seed: u64, rule: fn(&[Step], &mut Lines) -> Plan, sum: &mut Sum) {
    let mut thread = Thread::new(seed);
    for _ in 0..thread.dice.some(4) {
        if !thread.turns.is_empty() && thread.dice.chance(30) {
            let turn = thread.dice.below(thread.turns.len());
            thread.undo(turn, rule);
        }
        let start = (thread.steps.len(), thread.files.world.clone());
        thread.turns.push(start);
        for _ in 0..thread.dice.some(4) {
            if thread.dice.chance(40) {
                thread.by_hand();
            }
            let times = thread.dice.some(4);
            thread.step(|thread| thread.edit('C', times));
        }
        if thread.dice.chance(50) {
            thread.by_hand();
        }
    }
    let turn = thread.dice.below(thread.turns.len());
    let start = thread.turns[turn].1.clone();
    let before = thread.files.world.clone();
    thread.undo(turn, rule);
    sum.undos += 1;
    let hand = |world: &World| written_by('H', world);
    let lost: Vec<String> = hand(&before)
        .difference(&hand(&thread.files.world))
        .filter(|line| !thread.removed.contains(*line))
        .cloned()
        .collect();
    sum.lost += usize::from(!lost.is_empty());
    if thread.files.world == start {
        sum.clean += 1;
    }
    // And back again
    let undo = thread.steps[thread.steps.len() - 1..].to_vec();
    thread.know_all();
    let plan = rule(&undo, &mut thread.files);
    thread.put(&plan);
    sum.not_put_back += usize::from(thread.files.world != before);
}

fn run_many(threads: u64, rule: fn(&[Step], &mut Lines) -> Plan) -> Sum {
    let mut sum = Sum::default();
    for seed in 0..threads {
        run(seed, rule, &mut sum);
    }
    sum
}

/// `CAPY_UNDO_THREADS=400000 cargo test --release random_threads` for a large number
fn threads(few: u64) -> u64 {
    let many = std::env::var("CAPY_UNDO_THREADS").ok();
    many.and_then(|many| many.parse().ok()).unwrap_or(few)
}

#[test]
fn random_threads_never_lose_a_line_of_the_users() {
    let threads = threads(3_000);
    let sum = run_many(threads, plan);
    println!("{threads} threads: {sum:?}");
    assert_eq!((sum.lost, sum.not_put_back), (0, 0), "{sum:?}");
    // It isn't safe because nothing ever goes back
    assert!(sum.clean * 10 > sum.undos, "{sum:?}");
}

/// The test above is worth something: without the check it fails
#[test]
fn random_threads_do_lose_lines_without_the_check() {
    let sum = run_many(3_000, simple);
    println!("without the check: {sum:?}");
    assert!(sum.lost > 10, "{sum:?}");
}

fn lines(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

fn change(name: &str, before: Option<&[&str]>, after: Option<&[&str]>) -> Change {
    Change {
        path: path(name),
        before: before.map(|names| state(&lines(names))),
        after: after.map(|names| state(&lines(names))),
        ..Change::default()
    }
}

fn step(files: &[Change]) -> Step {
    Step {
        files: files.to_vec(),
        read: Some(Vec::new()),
        ..Step::default()
    }
}

/// The files now, and every content but these
fn files(now: &[(&str, &[&str])], steps: &[Step], without: &[&[&str]]) -> Lines {
    let mut files = Lines {
        world: now
            .iter()
            .map(|(name, content)| (name.to_string(), lines(content)))
            .collect(),
        contents: HashMap::new(),
    };
    let states = steps.iter().flat_map(|step| &step.files);
    let states = states.flat_map(|change| [&change.before, &change.after]);
    let known = states.flatten().filter_map(State::id);
    let known: Vec<String> = known.map(str::to_string).collect();
    for id in known {
        files.keep(&id.split('+').map(str::to_string).collect::<Vec<_>>());
    }
    for (_, content) in now {
        files.keep(&lines(content));
    }
    for content in without {
        files.contents.remove(&content.join("+"));
    }
    files
}

fn stays(plan: &Plan) -> Vec<(String, String)> {
    let stay = plan.stay.iter();
    stay.map(|(path, why)| {
        let root = std::path::Path::new("/p");
        (path.shown(root), why.text(root))
    })
    .collect()
}

#[test]
fn a_renamed_file_with_text_of_the_users_stays_and_says_whose_it_is() {
    // The user's edit is before capy's first step, and then the file is gone from there
    let steps = [
        step(&[change("a.rs", Some(&["one"]), Some(&["one", "mine"]))]),
        step(&[
            change("a.rs", Some(&["one", "mine", "yours"]), None),
            change("b.rs", None, Some(&["one", "mine", "yours"])),
        ]),
    ];
    let mut now = files(&[("b.rs", &["one", "mine", "yours"])], &steps, &[]);
    let plan = plan(&steps, &mut now);
    assert_eq!(plan.back, []);
    let expected = [
        ("a.rs", "you changed it too"),
        ("b.rs", "has text of yours from a.rs"),
    ];
    assert_eq!(stays(&plan), expected.map(|(a, b)| (a.into(), b.into())));
}

#[test]
fn a_file_whose_record_is_gone_stays_and_so_does_what_could_be_from_it() {
    let steps = [step(&[
        change("a.rs", Some(&["one"]), None),
        change("b.rs", None, Some(&["one"])),
        change("c.rs", Some(&["two"]), Some(&["three"])),
    ])];
    // All is known: everything goes back
    let now: &[(&str, &[&str])] = &[("b.rs", &["one"]), ("c.rs", &["three"])];
    assert_eq!(plan(&steps, &mut files(now, &steps, &[])).stay, []);
    // Nobody knows what c.rs was. b.rs has text that is in a.rs again, so that goes
    let some = plan(&steps, &mut files(now, &steps, &[&["two"]]));
    assert_eq!(stays(&some), [("c.rs".into(), "its record is gone".into())]);
    let none = plan(&steps, &mut files(now, &steps, &[&["one"]]));
    assert_eq!(none.back, []);
    assert_eq!(none.stay.len(), 3, "{none:?}");
}

#[test]
fn a_step_without_an_end_leaves_its_file() {
    let mut open = step(&[change("a.rs", Some(&["one"]), None)]);
    open.open = true;
    let steps = [step(&[change("b.rs", None, Some(&["two"]))]), open];
    let now: &[(&str, &[&str])] = &[("a.rs", &["half"]), ("b.rs", &["two"])];
    let after = plan(&steps, &mut files(now, &steps, &[]));
    assert_eq!(after.back.len(), 1);
    assert_eq!(after.stay, [(path("a.rs"), Why::Interrupted)]);
    // It never began to write
    let now: &[(&str, &[&str])] = &[("a.rs", &["one"]), ("b.rs", &["two"])];
    assert_eq!(plan(&steps, &mut files(now, &steps, &[])).stay, []);
}

#[test]
fn files_that_only_went_through_a_command_stay() {
    let moved_in = Change {
        came: true,
        ..change("notes", None, Some(&["mine"]))
    };
    let steps = [
        step(&[moved_in, change("new", None, Some(&["capys"]))]),
        // And somewhere else then
        step(&[
            change("notes", Some(&["mine"]), None),
            change("more", None, Some(&["mine", "capys too"])),
        ]),
    ];
    let now: &[(&str, &[&str])] = &[("more", &["mine", "capys too"]), ("new", &["capys"])];
    let plan = plan(&steps, &mut files(now, &steps, &[]));
    assert_eq!(plan.back.len(), 1);
    assert_eq!(plan.back[0].path, path("new"));
    let expected = ("more".into(), "has text of yours from notes".into());
    assert_eq!(stays(&plan), [expected]);
}

#[test]
fn a_file_starts_again_where_git_brought_it() {
    let by_git = Change {
        by_git: true,
        ..change("a", Some(&["one", "capys"]), Some(&["other"]))
    };
    let mut switch = step(&[by_git]);
    switch.branch = Some("other".into());
    let edit = step(&[change("a", Some(&["one"]), Some(&["one", "capys"]))]);
    let steps = [edit, switch.clone()];
    let after = plan(&steps, &mut files(&[("a", &["other"])], &steps, &[]));
    assert_eq!(after.back, []);
    assert_eq!(
        stays(&after),
        [("a".into(), "git moved it to other".into())]
    );
    // Edited there: it goes back to what the branch has
    let edit = step(&[change("a", Some(&["other"]), Some(&["other", "more"]))]);
    let steps = [steps[0].clone(), switch, edit];
    let now: &[(&str, &[&str])] = &[("a", &["other", "more"])];
    let after = plan(&steps, &mut files(now, &steps, &[]));
    assert_eq!(after.stay, []);
    assert_eq!(after.back[0].to, Some(state(&lines(&["other"]))));
}

#[test]
fn what_changed_while_a_task_ran_is_named_if_the_task_goes() {
    let mut meanwhile = step(&[
        change("a", Some(&["one"]), Some(&["one", "task"])),
        change("log", None, Some(&["task"])),
    ]);
    let mut outside = Outside {
        ran: "task 1".into(),
        named: true,
    };
    meanwhile.outside = Some(outside.clone());
    let edit = step(&[change("a", Some(&["zero"]), Some(&["one"]))]);
    let steps = [edit.clone(), meanwhile.clone()];
    let now: &[(&str, &[&str])] = &[("a", &["one", "task"]), ("log", &["task"])];
    let why = "changed while task 1 ran".to_string();
    let after = plan(&steps, &mut files(now, &steps, &[]));
    let expected = [("a".into(), why.clone()), ("log".into(), why.clone())];
    assert_eq!((after.back.len(), stays(&after)), (0, expected.to_vec()));
    // One from before goes on, and only explains
    outside.named = false;
    meanwhile.outside = Some(outside);
    let steps = [edit, meanwhile];
    let after = plan(&steps, &mut files(now, &steps, &[]));
    assert_eq!(stays(&after), [("a".into(), why)]);
}

/// Made by hand in the last moment of a command, and deleted by the next one. There is nothing to put back that is
/// sure to be the user's, but they have to know
#[test]
fn a_file_of_the_users_that_a_later_step_deleted_is_named() {
    let made = Change {
        theirs: true,
        ..change("notes", None, Some(&["mine"]))
    };
    let steps = [
        step(&[made]),
        step(&[change("notes", Some(&["mine"]), None)]),
    ];
    let plan = plan(&steps, &mut files(&[], &steps, &[]));
    assert_eq!(plan.back, []);
    let expected = [("notes".to_string(), "you changed it too".to_string())];
    assert_eq!(stays(&plan), expected);
}

/// A command copied a file of the user's, and they deleted theirs. Then the copy is the only one
#[test]
fn a_copy_of_a_file_that_is_gone_stays() {
    let mut steps = [step(&[
        change("copy", None, Some(&["mine"])),
        change("new", None, Some(&["capys"])),
    ])];
    let mine = (path("notes"), state(&lines(&["mine"])));
    steps[0].read = Some(vec![mine]);
    let now: &[(&str, &[&str])] = &[("copy", &["mine"]), ("new", &["capys"])];
    let after = plan(&steps, &mut files(now, &steps, &[]));
    let from = (
        "copy".to_string(),
        "has text of yours from notes".to_string(),
    );
    assert_eq!(stays(&after), [from]);
    // They only changed another line of it
    let still: &[(&str, &[&str])] = &[now[0], now[1], ("notes", &["mine", "more"])];
    let after = plan(&steps, &mut files(still, &steps, &[]));
    assert_eq!((after.back.len(), after.stay.len()), (2, 0));
    // Nobody knows what it read
    steps[0].read = None;
    let after = plan(&steps, &mut files(now, &steps, &[]));
    assert_eq!((after.back.len(), after.stay.len()), (0, 2));
}
