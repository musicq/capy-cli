//! The recorder with real files. The large test does what a thread does: random edits by capy's tools and by hand, and
//! undos, against a log of its own that knows who did what

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use super::super::rule::tests::Dice;
use super::*;

/// Every file: how it is, and its text
type World = BTreeMap<String, (char, String)>;

fn world(root: &Path) -> World {
    let mut world = World::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            if name == ".git" {
                continue;
            }
            let file = if meta.is_dir() {
                folders.push(path);
                continue;
            } else if meta.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                ('l', target.to_str().unwrap().to_string())
            } else {
                let x = meta.permissions().mode() & 0o100 != 0;
                let text = fs::read_to_string(&path).unwrap();
                (if x { 'x' } else { 'f' }, text)
            };
            world.insert(name.to_string(), file);
        }
    }
    world
}

fn by_hand(world: &World) -> BTreeSet<String> {
    let lines = world.values().flat_map(|(_, text)| text.lines());
    let lines = lines.filter(|line| line.starts_with('H'));
    lines.map(str::to_string).collect()
}

struct Thread {
    dice: Dice,
    root: PathBuf,
    names: usize,
    steps: Steps,
    records: Records,
    done: Vec<Step>,
    /// Who, and the files before and after
    log: Vec<(char, World, World)>,
    turns: Vec<(usize, usize)>,
    /// Files that were changed by hand right after a command
    at_once: BTreeSet<String>,
}

impl Thread {
    fn new(seed: u64, dir: &Path) -> Self {
        let root = dir.canonicalize().unwrap().join("project");
        fs::create_dir_all(&root).unwrap();
        let (recorder, records) = Recorder::new(&dir.join("undo"), &root, &dir.join("capy"));
        let mut thread = Self {
            dice: Dice::new(seed),
            root,
            names: 0,
            steps: Steps { recorder, turn: 1 },
            records,
            done: Vec::new(),
            log: Vec::new(),
            turns: Vec::new(),
            at_once: BTreeSet::new(),
        };
        for i in 0..10 {
            let folder = ["", "d0/", "d1/", "d2/e/"][i % 4];
            let text: String = (0..8).map(|_| thread.line('B')).collect();
            thread.write(&format!("{folder}f{i}.txt"), &text);
        }
        thread
    }

    fn line(&mut self, who: char) -> String {
        self.names += 1;
        format!("{who}{}\n", self.names)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.root.join(name);
        // A file may be where the folder was
        if fs::create_dir_all(path.parent().unwrap()).is_ok() {
            let _ = fs::write(path, text);
        }
    }

    /// A random edit of one file
    fn new_text(&mut self, who: char) -> (String, String) {
        let world = world(&self.root);
        let plain = world.iter().filter(|(_, (kind, _))| *kind != 'l');
        let plain: Vec<(&String, &String)> = plain.map(|(name, (_, text))| (name, text)).collect();
        if plain.is_empty() || self.dice.chance(20) {
            let folder = *self.dice.pick(&["", "d0/", "d1/", "d2/e/", "n/m/"]);
            let name = format!("{folder}{}.txt", self.line('n').trim());
            return (name, (0..3).map(|_| self.line(who)).collect());
        }
        let (name, text) = *self.dice.pick(&plain);
        let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_string).collect();
        let at = self.dice.below(lines.len() + 1);
        let new = self.line(who);
        match lines.get_mut(at).filter(|_| self.dice.chance(40)) {
            Some(line) => *line = new,
            None => lines.insert(at, new),
        }
        (name.clone(), lines.concat())
    }

    /// Any change that a person or a command can make
    fn any_edit(&mut self, who: char) {
        let world = world(&self.root);
        let names: Vec<&String> = world.keys().collect();
        let what = self.dice.below(20);
        if what < 11 || names.len() < 4 {
            let (name, text) = self.new_text(who);
            return self.write(&name, &text);
        }
        let name = (*self.dice.pick(&names)).clone();
        let path = self.root.join(&name);
        let is_link = world[&name].0 == 'l';
        match what {
            11..14 => fs::remove_file(path).unwrap(),
            14..16 => {
                let new = path.with_file_name(self.line('m').trim());
                fs::rename(path, new).unwrap();
            }
            16 if !is_link => {
                let mode = fs::metadata(&path).unwrap().permissions().mode();
                fs::set_permissions(path, fs::Permissions::from_mode(mode ^ 0o111)).unwrap();
            }
            17 if !is_link => {
                fs::remove_file(&path).unwrap();
                std::os::unix::fs::symlink(self.line(who).trim(), path).unwrap();
            }
            18 if !is_link => {
                let new = self.line('c');
                let new = self.root.join(new.trim());
                fs::copy(path, new).unwrap();
            }
            // A folder becomes a file
            19 => {
                let folder = self.root.join(self.dice.pick(&["d0", "d1"]));
                if folder.is_dir() {
                    fs::remove_dir_all(&folder).unwrap();
                    fs::write(folder, self.line(who)).unwrap();
                }
            }
            _ => {}
        }
    }

    fn logged<T>(&mut self, who: char, act: impl FnOnce(&mut Self) -> T) -> T {
        let before = world(&self.root);
        let result = act(self);
        let after = world(&self.root);
        self.log.push((who, before, after));
        result
    }

    /// What the session does with the records
    async fn record(&mut self) {
        let mut open = self.steps.recorder.open.subscribe();
        loop {
            tokio::select! {
                biased;
                news = self.records.recv() => self.take(news.unwrap()),
                _ = open.wait_for(|open| *open == 0) => break,
            }
        }
        while let Ok(news) = self.records.try_recv() {
            self.take(news);
        }
    }

    fn take(&mut self, news: News) {
        if let Some(written) = news.written {
            let _ = written.send(());
            return;
        }
        assert!(news.step.done);
        assert_eq!(news.step.unknown, None);
        self.done.push(Step {
            files: news.step.files,
            more: news.step.more,
            ran: news.step.ran,
            tree: news.step.tree,
            ..Step::default()
        });
    }

    /// A command that changes some files, in any way
    async fn command(&mut self) {
        let before = world(&self.root);
        let steps = self.steps.clone();
        let begin = steps.begin_command("call", "a command", Box::new(|| true));
        let open = tokio::join!(begin, async {
            let news = self.records.recv().await.unwrap();
            self.take(news);
        });
        for _ in 0..self.dice.some(4) {
            self.any_edit('C');
        }
        open.0.expect("a step").end();
        let after = world(&self.root);
        self.log.push(('C', before, after));
        if self.dice.chance(20) {
            // At once, while capy still looks. The clock of the disk may be a little behind
            tokio::time::sleep(Duration::from_millis(30)).await;
            self.logged('H', |thread| {
                let (name, text) = thread.new_text('H');
                thread.write(&name, &text);
                // Nobody can tell whether the command had changed it too
                thread.at_once.insert(name);
            });
        }
        self.record().await;
    }

    async fn file_tool(&mut self) {
        let before = world(&self.root);
        let (name, text) = self.new_text('C');
        let path = self.root.join(&name);
        let steps = self.steps.clone();
        let begin = steps.begin_file("call", path.to_str().unwrap());
        let open = tokio::join!(begin, async {
            let news = self.records.recv().await.unwrap();
            self.take(news);
        });
        self.write(&name, &text);
        drop(open.0.expect("a step"));
        self.record().await;
        self.log.push(('C', before, world(&self.root)));
    }

    async fn go_back(&mut self, steps: Vec<Step>) -> (Plan, Done) {
        let recorder = self.steps.recorder.clone();
        let (plan, _) = recorder.plan(steps.clone()).await.unwrap();
        let ready = recorder.prepare(steps.clone(), plan.back.clone()).await;
        let ready = ready.unwrap();
        assert_eq!(ready, plan);
        let done = recorder.carry_out(steps, ready).await.unwrap();
        (plan, done)
    }

    async fn undo(&mut self, turn: usize) -> Done {
        let before = world(&self.root);
        let (first, first_in_log) = self.turns[turn];
        let (plan, done) = self.go_back(self.done[first..].to_vec()).await;
        let after = world(&self.root);
        assert_eq!(after, self.expected(first_in_log, &before, &plan, &done));
        self.log.push(('C', before, after));
        self.done.push(Step {
            files: done.files.clone(),
            ..Step::default()
        });
        self.turns.truncate(turn);
        done
    }

    /// What has to be there after the undo, from the log alone: a file that only capy changed is as before, and all
    /// others are as they are. The check can keep more, but it has to say so
    fn expected(&self, first: usize, now: &World, plan: &Plan, done: &Done) -> World {
        let mut expected = now.clone();
        let log = &self.log[first..];
        let worlds = log.iter().flat_map(|(_, before, after)| [before, after]);
        let names: BTreeSet<&String> = worlds.flat_map(|world| world.keys()).collect();
        for name in names {
            let mut events: Vec<(char, Option<&_>, Option<&_>)> = Vec::new();
            for (who, before, after) in log {
                let (before, after) = (before.get(name), after.get(name));
                match events.last_mut() {
                    _ if before == after => {}
                    Some((last, _, end)) if *last == 'H' && *who == 'H' => *end = after,
                    _ => events.push((*who, before, after)),
                }
            }
            events.retain(|(who, before, after)| *who == 'C' || before != after);
            let capys = events.iter().skip_while(|(who, ..)| *who == 'H');
            let capys: Vec<_> = capys.collect();
            if capys.is_empty() || capys.iter().any(|(who, ..)| *who == 'H') {
                continue;
            }
            let path = self.root.join(name);
            let why = done.stay.iter().find(|(stay, _)| stay.0 == path);
            if matches!(why, Some((_, Why::TextFrom(_) | Why::InTheWay))) {
                continue;
            }
            if matches!(why, Some((_, Why::Changed))) && self.at_once.contains(name) {
                continue;
            }
            assert_eq!(why, None, "{name}: {plan:#?}");
            match capys[0].1 {
                Some(file) => expected.insert(name.clone(), file.clone()),
                None => expected.remove(name),
            };
        }
        expected
    }
}

/// One thread of capy's. Returns whether something went back
async fn run(seed: u64) -> bool {
    // A failure says which one it was
    println!("thread {seed}");
    let dir = tempfile::tempdir().unwrap();
    let mut thread = Thread::new(seed, dir.path());
    for _ in 0..thread.dice.some(4) {
        if !thread.turns.is_empty() && thread.dice.chance(35) {
            let turn = thread.dice.below(thread.turns.len());
            thread.undo(turn).await;
        }
        let start = (thread.done.len(), thread.log.len());
        thread.turns.push(start);
        for _ in 0..thread.dice.some(5) {
            if thread.dice.chance(35) {
                thread.logged('H', |thread| thread.any_edit('H'));
            }
            match thread.dice.chance(50) {
                true => thread.command().await,
                false => thread.file_tool().await,
            }
        }
        for _ in 0..thread.dice.below(3) {
            thread.logged('H', |thread| thread.any_edit('H'));
        }
    }
    let before = world(&thread.root);
    let turn = thread.dice.below(thread.turns.len());
    let done = thread.undo(turn).await;
    let after = world(&thread.root);
    let lost: Vec<_> = by_hand(&before)
        .difference(&by_hand(&after))
        .cloned()
        .collect();
    // A line by hand can be gone only if it was gone when capy's step began
    assert_eq!(lost, [""; 0], "seed {seed}");
    // /redo gives back exactly what was there
    let undo = thread.done.last().cloned().into_iter().collect();
    thread.go_back(undo).await;
    assert_eq!(world(&thread.root), before, "seed {seed}");
    !done.files.is_empty()
}

/// `CAPY_UNDO_DISK=300` for more, `CAPY_UNDO_DISK=1154..1155` for one that failed
#[test]
fn random_threads_on_a_real_disk() {
    let many = std::env::var("CAPY_UNDO_DISK").ok();
    let many = many.as_deref().unwrap_or("24");
    let (from, to) = many.split_once("..").unwrap_or(("0", many));
    let (from, to): (u64, u64) = (from.parse().unwrap(), to.parse().unwrap());
    // Most of the time they wait for git
    let went_back = std::thread::scope(|scope| {
        let some = |first: u64| {
            move || {
                let runtime = tokio::runtime::Builder::new_current_thread();
                let runtime = { runtime }.enable_all().build().unwrap();
                let seeds = (from + first..to).step_by(4);
                seeds.filter(|seed| runtime.block_on(run(*seed))).count()
            }
        };
        let parts: Vec<_> = (0..4).map(|first| scope.spawn(some(first))).collect();
        parts
            .into_iter()
            .map(|part| part.join().unwrap())
            .sum::<usize>()
    });
    let threads = to - from;
    assert!(
        went_back as u64 * 2 > threads || threads < 24,
        "{went_back} of {threads}"
    );
}
