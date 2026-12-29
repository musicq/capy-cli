//! The store with real files and the real git

use std::io::Write as _;
use std::os::unix::fs::symlink;
use std::process::Command;

use super::super::git::Blobs;
use super::*;

pub struct Place {
    _dir: tempfile::TempDir,
    pub root: PathBuf,
    own: PathBuf,
}

/// git as a user runs it, without this machine's settings
pub fn git(at: &Path, args: &[&str]) -> String {
    let (worked, text) = try_git(at, args);
    assert!(worked, "git {args:?}: {text}");
    text
}

fn try_git(at: &Path, args: &[&str]) -> (bool, String) {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.as_bytes().starts_with(b"GIT_") {
            git.env_remove(name);
        }
    }
    for setting in [
        "user.name=A",
        "user.email=a@example.com",
        "init.defaultBranch=main",
        "protocol.file.allow=always",
        "commit.gpgSign=false",
        "core.hooksPath=/dev/null",
        "core.autocrlf=false",
        "core.fsmonitor=false",
    ] {
        git.args(["-c", setting]);
    }
    let output = git.current_dir(at).args(args).output().unwrap();
    let text = [output.stdout, output.stderr].concat();
    (output.status.success(), text_of(&text))
}

fn text_of(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

fn until() -> Until {
    Until::within(Duration::from_secs(120))
}

impl Place {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("project");
        fs::create_dir(&root).unwrap();
        Self {
            _dir: dir,
            root,
            own: base.join("own"),
        }
    }

    fn with_git() -> Self {
        let place = Self::new();
        git(&place.root, &["init", "-q"]);
        place
    }

    fn git(&self, args: &[&str]) -> String {
        git(&self.root, args)
    }

    fn commit(&self, title: &str) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-qm", title]);
    }

    fn put(&self, name: &str, content: impl AsRef<[u8]>) {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn own(&self) -> Own {
        Own {
            dir: self.own.clone(),
            top: self.root.clone(),
            project: Project::find(&self.root, &until()).unwrap(),
        }
    }

    fn store(&self) -> Store {
        Store::open(self.own(), &until()).unwrap()
    }

    fn contents(&self) -> Contents {
        let mut contents = Contents::new(self.own.join("../files"));
        contents.blobs = Some(Blobs::new(self.own()));
        contents
    }

    /// Every file of the project's git folder, with its content
    fn inside_git(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut folders = vec![self.root.join(".git")];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap().flatten() {
                match entry.file_type().unwrap().is_dir() {
                    true => folders.push(entry.path()),
                    false => {
                        files.insert(entry.path(), fs::read(entry.path()).unwrap());
                    }
                }
            }
        }
        files
    }
}

/// `name: before -> after`, a missing file as `-`, and marks for the rest
fn shown(place: &Place, difference: &Difference) -> Vec<String> {
    let contents = place.contents();
    let state = |state: &Option<State>| match state {
        None => "-".to_string(),
        Some(State::Other { why, .. }) => format!("{why:?}"),
        Some(state) => {
            let content = contents.get(state.id().unwrap());
            let content = content.map(|c| String::from_utf8_lossy(&c).trim().to_string());
            let kind = match state {
                State::Link { .. } => "@",
                State::File { x: true, .. } => "*",
                _ => "",
            };
            format!("{kind}{}", content.unwrap_or_else(|_| "gone".into()))
        }
    };
    let files = difference.files.iter().map(|change| {
        format!(
            "{}: {} -> {}{}{}",
            change.path.shown(&place.root),
            state(&change.before),
            state(&change.after),
            if change.by_git { " by git" } else { "" },
            if change.came { " came" } else { "" },
        )
    });
    files.collect()
}

fn step(place: &Place, store: &mut Store, act: impl FnOnce()) -> Difference {
    let before = store.snapshot(&until()).unwrap();
    act();
    let after = store.snapshot(&until()).unwrap();
    let contents = place.contents();
    store
        .difference(&before, &after, &contents, &until())
        .unwrap()
}

#[test]
fn bytes_stay_as_they_are_and_no_program_of_the_project_runs() {
    let p = Place::with_git();
    let ran = p.root.with_file_name("ran");
    let program = format!("touch '{}'; tr a-z A-Z", ran.display());
    p.git(&["config", "filter.loud.clean", &program]);
    p.git(&["config", "filter.loud.smudge", "cat"]);
    p.git(&["config", "core.autocrlf", "true"]);
    p.put(
        ".gitattributes",
        "*.loud filter=loud\n*.id ident\n*.wide working-tree-encoding=UTF-16LE text\n*.txt text\n",
    );
    let wide: Vec<u8> = "wide\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let files: [(&str, &[u8]); 5] = [
        ("dos.txt", b"one\r\ntwo\r\n"),
        ("a.loud", b"quiet\n"),
        ("a.id", b"$Id: something of mine $\n"),
        ("a.wide", &wide),
        ("plain.rs", b"plain\n"),
    ];
    for (name, content) in files {
        p.put(name, content);
    }
    p.commit("one");
    assert!(ran.exists());
    fs::remove_file(&ran).unwrap();
    let fsmonitor = p.root.with_file_name("monitor");
    p.git(&[
        "config",
        "core.fsmonitor",
        &format!("touch '{}'", fsmonitor.display()),
    ]);
    let inside = p.inside_git();

    let mut store = p.store();
    let difference = step(&p, &mut store, || {
        for (name, _) in files {
            p.put(name, "other\n");
        }
    });
    assert_eq!(difference.files.len(), files.len());
    let contents = p.contents();
    for change in &difference.files {
        let name = change.path.shown(&p.root);
        let (_, content) = files.iter().find(|(of, _)| *of == name).unwrap();
        let before = change.before.as_ref().unwrap().id().unwrap();
        assert_eq!(contents.get(before).unwrap(), *content, "{name}");
    }
    assert!(!ran.exists() && !fsmonitor.exists());
    assert!(p.inside_git() == inside, "the project's git was written to");
}

#[test]
fn everything_that_can_happen_to_a_file() {
    let p = Place::with_git();
    p.put(".gitignore", "dist/\n.env\n*.log\n");
    p.put("dist/kept.js", "kept");
    p.put("edit", "1");
    p.put("delete", "1");
    p.put("rename", "to be renamed");
    p.put("mode", "1");
    p.put("folder", "1");
    p.put("d/f", "1");
    p.put("large", "small");
    p.git(&["add", "-A"]);
    p.git(&["add", "-f", "dist/kept.js"]);
    p.git(&["commit", "-qm", "1"]);
    p.put("staged", "staged");
    p.git(&["add", "staged"]);
    p.put("private", "1");
    fs::set_permissions(p.root.join("private"), fs::Permissions::from_mode(0o600)).unwrap();
    p.put(".env", "KEY=1");
    p.put("a.log", "1");
    p.put("dist/other.js", "1");
    let outside = p.root.with_file_name("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("f"), "private").unwrap();

    let mut store = p.store();
    let odd = "ünï \"cödé\"\nline";
    let difference = step(&p, &mut store, || {
        p.put("edit", "2");
        p.put("staged", "2");
        p.put("dist/kept.js", "2");
        p.put("dist/other.js", "2");
        p.put(".env", "KEY=longer");
        p.put("a.log", "longer");
        p.put("new.log", "new");
        p.put(odd, "odd");
        p.put("large", vec![b'x'; MAX_FILE as usize + 1]);
        for name in ["delete", "private", "folder"] {
            fs::remove_file(p.root.join(name)).unwrap();
        }
        fs::rename(p.root.join("rename"), p.root.join("renamed")).unwrap();
        fs::set_permissions(p.root.join("mode"), fs::Permissions::from_mode(0o755)).unwrap();
        p.put("folder/in", "in");
        fs::remove_dir_all(p.root.join("d")).unwrap();
        symlink(&outside, p.root.join("d")).unwrap();
        symlink("edit", p.root.join("link")).unwrap();
        fs::create_dir(p.root.join("empty")).unwrap();
    });
    let link = format!("d: - -> @{}", outside.display());
    let odd = format!("{odd}: - -> odd");
    let mut expected = vec![
        &link[..],
        "d/f: 1 -> -",
        "delete: 1 -> -",
        "dist/kept.js: kept -> 2",
        "edit: 1 -> 2",
        "folder: 1 -> -",
        "folder/in: - -> in",
        "large: small -> Large",
        "link: - -> @edit",
        "mode: 1 -> *1",
        "private: 1 -> -",
        "rename: to be renamed -> -",
        "renamed: - -> to be renamed",
        "staged: staged -> 2",
        &odd,
    ];
    expected.sort_unstable();
    let mut found = shown(&p, &difference);
    found.sort_unstable();
    assert_eq!(found, expected);
    let private = |change: &&Change| change.path.0.ends_with("private");
    let private = difference.files.iter().find(private).unwrap();
    assert_eq!(private.mode, Some(0o600));
    let ignored: Vec<String> = difference
        .ignored
        .iter()
        .map(|path| path.shown(&p.root))
        .collect();
    // `dist` holds a file that isn't ignored, so git looks into it
    assert_eq!(ignored, [".env", "a.log", "dist/other.js"]);
    // Nothing else
    let nothing = step(&p, &mut store, || {});
    assert!(nothing.files.is_empty() && nothing.ignored.is_empty());
    // The large one is known by its size
    let difference = step(&p, &mut store, || {
        p.put("large", vec![b'x'; MAX_FILE as usize + 2]);
    });
    assert_eq!(shown(&p, &difference), ["large: Large -> Large"]);
    // The next process finds the same
    drop(store);
    let difference = step(&p, &mut p.store(), || p.put("edit", "3"));
    assert_eq!(shown(&p, &difference), ["edit: 2 -> 3"]);
}

#[test]
fn repositories_inside() {
    let p = Place::with_git();
    p.put("a", "a");
    p.commit("1");
    let lib = p.root.with_file_name("lib");
    fs::create_dir(&lib).unwrap();
    git(&lib, &["init", "-q"]);
    fs::write(lib.join("l.c"), "l").unwrap();
    git(&lib, &["add", "-A"]);
    git(&lib, &["commit", "-qm", "l"]);
    p.git(&["submodule", "-q", "add", lib.to_str().unwrap(), "sub"]);
    p.commit("sub");
    p.put("nested/n", "n");
    p.put("nested/.gitignore", "out\n");
    p.put("nested/out", "1");
    p.put("nested/deep/d", "d");
    git(&p.root.join("nested"), &["init", "-q"]);
    git(&p.root.join("nested/deep"), &["init", "-q"]);
    let mut store = p.store();
    let difference = step(&p, &mut store, || {
        p.put("sub/l.c", "l2");
        p.put("sub/new", "new");
        p.put("nested/n", "n2");
        p.put("nested/out", "2");
        p.put("nested/new", "new");
        fs::remove_file(p.root.join("nested/deep/d")).unwrap();
    });
    let expected = [
        "nested/deep/d: d -> -",
        "nested/n: n -> n2",
        "nested/new: - -> new",
        "sub/l.c: l -> l2",
        "sub/new: - -> new",
    ];
    assert_eq!(shown(&p, &difference), expected);
    // And with one that is made meanwhile
    let difference = step(&p, &mut store, || {
        p.put("nested/n", "n3");
        p.put("later/x", "x");
        git(&p.root.join("later"), &["init", "-q"]);
    });
    assert_eq!(
        shown(&p, &difference),
        ["later/x: - -> x", "nested/n: n2 -> n3"]
    );
}

/// What git does by itself stays with the branch
#[test]
fn where_git_went() {
    // What runs, the files with ` by git` or without, the commits, and whether it was more than that
    type Case = (
        &'static str,
        &'static [&'static str],
        &'static [&'static str],
        bool,
    );
    let cases: [Case; 9] = [
        (
            "echo x > a; git commit -qam x",
            &["a: a2 -> x"],
            &["x"],
            false,
        ),
        (
            "echo x > a; git commit -qam x; git commit -q --amend -m y; echo y > a; git commit -qam z",
            &["a: a2 -> y"],
            &["y", "z"],
            false,
        ),
        (
            "git switch -q other",
            &["b: b -> b-other by git", "new: - -> n by git"],
            &[],
            true,
        ),
        (
            "git switch -q other; echo mine > a; echo more > new",
            &["a: a2 -> mine", "b: b -> b-other by git", "new: - -> more"],
            &[],
            true,
        ),
        (
            "git merge -q other",
            &["b: b -> b-other by git", "new: - -> n by git"],
            &[],
            true,
        ),
        // The user's own change, which was in no commit
        ("git reset -q --hard", &["c: mine -> c"], &[], false),
        (
            "git reset -q --hard HEAD~1",
            &["a: a2 -> a by git", "c: mine -> c"],
            &[],
            true,
        ),
        ("git stash -q", &["c: mine -> c"], &[], false),
        ("git checkout -q -- c", &["c: mine -> c"], &[], false),
    ];
    std::thread::scope(|scope| {
        for (command, files, commits, moved) in cases {
            scope.spawn(move || {
                let p = Place::with_git();
                for name in ["a", "b", "c"] {
                    p.put(name, format!("{name}\n"));
                }
                p.commit("1");
                p.put("a", "a2\n");
                p.commit("2");
                p.git(&["switch", "-qc", "other"]);
                p.put("b", "b-other\n");
                p.put("new", "n\n");
                p.commit("o");
                p.git(&["switch", "-q", "main"]);
                p.put("c", "mine\n");
                let difference = step(&p, &mut p.store(), || {
                    for part in command.split("; ") {
                        match part.strip_prefix("git ") {
                            Some(args) => {
                                p.git(&args.split(' ').collect::<Vec<_>>());
                            }
                            None => {
                                let (text, name) = part[5..].split_once(" > ").unwrap();
                                p.put(name, format!("{text}\n"));
                            }
                        }
                    }
                });
                assert_eq!(shown(&p, &difference), files, "{command}");
                let git = difference.git.unwrap_or_default();
                let titles: Vec<&str> = git.commits.iter().map(|c| &c.title[..]).collect();
                assert_eq!((&titles[..], git.moved), (commits, moved), "{command}");
                if command.contains("switch") {
                    assert_eq!((&git.from[..], &git.to[..]), ("main", "other"));
                }
            });
        }
    });
}

#[test]
fn converted_files_stay_with_their_branch_too() {
    let p = Place::with_git();
    p.put(".gitattributes", "*.txt text eol=crlf\n*.bin filter=big\n");
    // Like git-lfs: the repository has a pointer
    let pointer = pointer(b"large one\n");
    let clean = format!("cat >/dev/null; printf '%s' '{pointer}'");
    p.git(&["config", "filter.big.clean", &clean]);
    p.git(&[
        "config",
        "filter.big.smudge",
        "cat >/dev/null; echo large one",
    ]);
    p.put("a.txt", "one\r\n");
    p.commit("1");
    p.git(&["switch", "-qc", "other"]);
    p.put("a.txt", "two\r\n");
    p.put("b.bin", "large one\n");
    p.commit("2");
    let mut store = p.store();
    let difference = step(&p, &mut store, || {
        p.git(&["switch", "-q", "main"]);
    });
    let expected = ["a.txt: two -> one by git", "b.bin: large one -> - by git"];
    assert_eq!(shown(&p, &difference), expected);
    let difference = step(&p, &mut store, || {
        p.git(&["switch", "-q", "other"]);
    });
    let expected = ["a.txt: one -> two by git", "b.bin: - -> large one by git"];
    assert_eq!(shown(&p, &difference), expected);
}

#[test]
fn a_merge_that_waits_and_what_the_project_cleans_up() {
    let p = Place::with_git();
    p.put("a", "a\n");
    p.commit("1");
    p.git(&["switch", "-qc", "other"]);
    p.put("a", "o\n");
    p.commit("o");
    p.git(&["switch", "-q", "main"]);
    p.put("a", "m\n");
    p.commit("m");
    assert!(!try_git(&p.root, &["merge", "other"]).0);
    p.put("staged", "only staged\n");
    p.git(&["add", "staged"]);
    let mut store = p.store();
    let difference = step(&p, &mut store, || {
        p.put("a", "resolved\n");
        p.put("staged", "2\n");
    });
    p.git(&["reset", "-q", "--hard"]);
    p.git(&["reflog", "expire", "--expire=now", "--all"]);
    p.git(&["gc", "-q", "--prune=now"]);
    let shown = shown(&p, &difference);
    assert!(shown[0].starts_with("a: <<<<<<<"), "{shown:?}");
    assert_eq!(shown[1], "staged: only staged -> 2");
}

#[test]
fn files_that_git_was_told_not_to_look_at() {
    let p = Place::with_git();
    for name in ["assumed", "skipped", "other"] {
        p.put(name, name);
    }
    p.commit("1");
    p.git(&["update-index", "--assume-unchanged", "assumed"]);
    p.git(&["update-index", "--skip-worktree", "skipped"]);
    p.put("assumed", "2");
    p.put("skipped", "2");
    let change = || {
        p.put("assumed", "3");
        p.put("skipped", "3");
    };
    let difference = step(&p, &mut p.store(), change);
    let expected = ["assumed: 2 -> 3", "skipped: 2 -> 3"];
    assert_eq!(shown(&p, &difference), expected);
    // An index in two parts is of no use
    let p = Place::with_git();
    p.put("a", "a");
    p.commit("1");
    p.git(&["update-index", "--split-index"]);
    let difference = step(&p, &mut p.store(), || p.put("a", "b"));
    assert_eq!(shown(&p, &difference), ["a: a -> b"]);
}

#[test]
fn a_folder_without_git_and_one_that_is_too_large() {
    let p = Place::new();
    p.put("a", "1");
    let old = SystemTime::now() - Duration::from_secs(3600);
    let set_old = |path: &Path| {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(old).unwrap();
    };
    let elsewhere = p.root.with_file_name("notes.txt");
    fs::write(&elsewhere, "mine").unwrap();
    set_old(&elsewhere);
    set_old(&p.root.join("a"));
    let mut store = p.store();
    let difference = step(&p, &mut store, || {
        // From another folder, and from this one
        fs::rename(&elsewhere, p.root.join("notes.txt")).unwrap();
        fs::write(p.root.join("copy"), "1").unwrap();
        set_old(&p.root.join("copy"));
        p.put("new", "new");
    });
    let expected = ["copy: - -> 1", "new: - -> new", "notes.txt: - -> mine came"];
    assert_eq!(shown(&p, &difference), expected);
    assert_eq!(difference.git, None);
    for i in 0..=MAX_FILES {
        fs::write(p.root.join(format!("f{i}")), "").unwrap();
    }
    assert_eq!(store.snapshot(&until()).unwrap_err(), Problem::TooLarge);
}

/// What a killed `git init` was seen to leave
#[test]
fn a_store_that_was_only_half_made_is_made_again() {
    for left in [
        &["config", "config.lock"][..],
        &["config", "HEAD.lock"],
        &["config", "HEAD"],
    ] {
        let p = Place::with_git();
        p.put("a", "1\n");
        fs::create_dir(&p.own).unwrap();
        for name in left {
            fs::write(p.own.join(name), "").unwrap();
        }
        let difference = step(&p, &mut p.store(), || p.put("a", "2\n"));
        assert_eq!(shown(&p, &difference), ["a: 1 -> 2"], "{left:?}");
    }
}

/// capy ended while it still sorted out what the project's git had converted
#[test]
fn a_half_sorted_index_isnt_trusted_by_the_next_capy() {
    let p = Place::with_git();
    p.put(".gitattributes", "*.txt text eol=crlf\n");
    p.put("a.txt", "one\r\n");
    // Git reads a file again that is as new as the index
    let file = fs::File::options().write(true).open(p.root.join("a.txt"));
    let earlier = SystemTime::now() - Duration::from_secs(3600);
    file.unwrap().set_modified(earlier).unwrap();
    p.commit("1");
    make(&p.own, &until()).unwrap();
    let ended = Store::open(p.own(), &Until::within(Duration::ZERO));
    assert_eq!(ended.err(), Some(Problem::Slow));
    assert!(p.own.join("index").exists());

    let difference = step(&p, &mut p.store(), || p.put("a.txt", "two\r\n"));
    let before = difference.files[0].before.as_ref().unwrap();
    let content = p.contents().get(before.id().unwrap()).unwrap();
    assert_eq!(content, b"one\r\n");
}

/// Its git says on stderr that a folder of the project isn't there, and goes on
#[test]
fn a_git_that_complains_still_gives_the_contents() {
    let p = Place::with_git();
    p.put("a", "1\n");
    p.commit("1");
    let borrowed = p.root.join(".git/objects/info/alternates");
    fs::write(borrowed, "/a/clone/that/was/deleted\n").unwrap();
    let difference = step(&p, &mut p.store(), || p.put("a", "2\n"));
    assert_eq!(shown(&p, &difference), ["a: 1 -> 2"]);
}

#[test]
fn a_look_that_takes_too_long_ends() {
    let p = Place::with_git();
    p.put("a", "1");
    let mut store = p.store();
    let now = Until::within(Duration::ZERO);
    assert_eq!(store.snapshot(&now).unwrap_err(), Problem::Slow);
    // And the next one works
    assert!(store.snapshot(&until()).is_ok());
}

#[test]
fn the_log_of_head_says_what_happened() {
    let line = |ids: &str, what: &str| format!("{ids} A <a@b> 1700000000 +0100\t{what}\n");
    let one = line("aaaaaaaa bbbbbbbbb", "commit: Say: hello");
    let (commits, only) = commits_in(one.as_bytes());
    let commit = Commit {
        id: "bbbbbbb".into(),
        title: "Say: hello".into(),
    };
    assert_eq!((commits, only), (vec![commit], true));
    let rebase = one + &line("bbbbbbbbb ccccccccc", "rebase (finish): returning");
    let (commits, only) = commits_in(rebase.as_bytes());
    assert_eq!((commits.len(), only), (1, false));
    assert_eq!(commits_in(b""), (Vec::new(), false));
    let stash = line("bbbbbbbbb bbbbbbbbb", "reset: moving to HEAD");
    assert_eq!(commits_in(stash.as_bytes()), (Vec::new(), true));
}

/// It was there, and nobody knows what was in it. It must not look like a new one
#[test]
fn a_file_that_git_stops_to_ignore_isnt_new() {
    let p = Place::with_git();
    p.put(".gitignore", ".env\nlocal/\n");
    p.put(".env", "KEY=1\n");
    p.put("quiet", "");
    p.put("local/notes", "mine\n");
    p.put("local/quiet", "mine\n");
    p.put("in/.gitignore", ".env\n");
    p.put("in/.env", "KEY=1\n");
    git(&p.root.join("in"), &["init", "-q"]);
    let mut store = p.store();
    // Older than the command, by more than some disks count
    std::thread::sleep(Duration::from_millis(2_500));
    let difference = step(&p, &mut store, || {
        p.put(".gitignore", "");
        p.put("in/.gitignore", "");
        // As `sed -i` does it
        for name in [".env", "local/notes", "in/.env"] {
            fs::remove_file(p.root.join(name)).unwrap();
            p.put(name, "changed\n");
        }
    });
    let mut found = shown(&p, &difference);
    found.retain(|line| !line.starts_with(".gitignore") && !line.starts_with("in/.gitignore"));
    assert_eq!(
        found,
        [
            ".env: Ignored -> changed",
            "in/.env: Ignored -> changed",
            "local/notes: Ignored -> changed",
        ]
    );
}

/// Its text is nowhere else. A copy of a file that is here is another matter, also if it has the time of that one
#[test]
fn a_file_that_a_command_moves_here_and_changes_isnt_new() {
    let p = Place::new();
    p.put("a", "1\n");
    let elsewhere = p.root.with_file_name("notes.txt");
    fs::write(&elsewhere, "mine\n").unwrap();
    let mut store = p.store();
    std::thread::sleep(Duration::from_millis(2_500));
    let add = |name: &str| {
        let file = fs::File::options().append(true).open(p.root.join(name));
        file.unwrap().write_all(b"more\n").unwrap();
    };
    let difference = step(&p, &mut store, || {
        fs::rename(&elsewhere, p.root.join("notes.txt")).unwrap();
        // A clone on a Mac
        fs::copy(p.root.join("a"), p.root.join("copy")).unwrap();
        add("notes.txt");
        add("copy");
    });
    let expected = ["copy: - -> 1\nmore", "notes.txt: - -> mine\nmore came"];
    assert_eq!(shown(&p, &difference), expected);
}
