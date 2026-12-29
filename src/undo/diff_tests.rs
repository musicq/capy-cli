use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use super::super::Change;
use super::*;

struct Folder {
    dir: tempfile::TempDir,
    contents: Contents,
    steps: Vec<Step>,
}

impl Folder {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self {
            contents: Contents::new(dir.path().join("copies")),
            dir,
            steps: Vec::new(),
        }
    }

    /// capy changes the file from this to that
    fn change(&mut self, name: &str, from: Option<&[u8]>, to: Option<&[u8]>) -> &mut Change {
        let state = |text: Option<&[u8]>| {
            text.map(|text| State::File {
                id: self.contents.keep(text).unwrap(),
                x: false,
            })
        };
        let change = Change {
            path: FilePath(self.dir.path().join(name)),
            before: state(from),
            after: state(to),
            ..Change::default()
        };
        self.is_now(name, to);
        self.steps.push(Step {
            files: vec![change],
            ..Step::default()
        });
        &mut self.steps.last_mut().unwrap().files[0]
    }

    fn is_now(&self, name: &str, text: Option<&[u8]>) {
        let path = self.dir.path().join(name);
        match text {
            Some(text) => fs::write(path, text).unwrap(),
            None => drop(fs::remove_file(path)),
        }
    }

    fn within(&self, time: Duration) -> (Vec<DiffFile>, usize) {
        let until = Instant::now() + time;
        diff(&self.steps, &self.contents, self.dir.path(), until)
    }

    fn files(&self) -> Vec<DiffFile> {
        self.within(Duration::from_secs(60)).0
    }

    /// The files as one text each
    fn text(&self) -> Vec<String> {
        let file = |file: DiffFile| {
            let mut text = format!(
                "{} {:?} +{} -{}",
                file.path, file.how, file.added, file.removed
            );
            for hunk in &file.hunks {
                text += &format!("\n@{},{}\n{}", hunk.before, hunk.now, hunk.lines.join("\n"));
            }
            text + &file
                .note
                .map(|note| format!(": {note}"))
                .unwrap_or_default()
        };
        self.files().into_iter().map(file).collect()
    }
}

#[test]
fn each_file_from_what_it_was_to_what_it_is() {
    let mut folder = Folder::new();
    let from: String = (1..=20).map(|n| format!("{n}\n")).collect();
    let to = from.replace("5\n6\n", "five\n6\n").replace("18\n", "");
    folder.change("a", Some(from.as_bytes()), Some(to.as_bytes()));
    folder.change("gone", Some(b"x"), None);
    folder.change("new", None, Some(b"1\n"));
    // The user goes on with it
    folder.is_now("new", Some(b"1\n2\n"));
    assert_eq!(
        folder.text(),
        [
            "a Changed +1 -2\n@2,2\n 2\n 3\n 4\n-5\n+five\n 6\n 7\n 8\n@15,15\n 15\n 16\n 17\n-18\n 19\n 20",
            "gone Deleted +0 -1\n@1,1\n-x\n\\ No newline at end of file",
            "new New +2 -0\n@1,1\n+1\n+2",
        ]
    );
}

#[test]
fn what_is_again_as_it_was_isnt_here() {
    let mut folder = Folder::new();
    folder.change("a", Some(b"1\n"), Some(b"2\n"));
    folder.change("a", Some(b"2\n"), Some(b"3\n"));
    folder.change("b", None, Some(b"2\n"));
    assert_eq!(folder.files().len(), 2);
    folder.is_now("a", Some(b"1\n"));
    folder.is_now("b", None);
    assert_eq!(folder.files(), []);
}

#[test]
fn what_git_did_doesnt_count_but_what_came_after_it_does() {
    let mut folder = Folder::new();
    folder.change("a", Some(b"1\n"), Some(b"2\n")).by_git = true;
    folder.change("b", Some(b"1\n"), Some(b"2\n")).by_git = true;
    folder.change("b", Some(b"2\n"), Some(b"3\n"));
    assert_eq!(folder.text(), ["b Changed +1 -1\n@1,1\n-2\n+3"]);
}

#[test]
fn a_file_without_lines_says_why() {
    let mut folder = Folder::new();
    let known = Some(&b"1\n"[..]);
    folder.change("binary", known, Some(b"\0"));
    folder.change("ignored", known, Some(b"2\n")).before = Some(State::Other {
        why: NoCopy::Ignored,
        size: 1,
        time: 1,
    });
    folder.change("lost", known, Some(b"2\n")).before = Some(State::File {
        id: "00".repeat(20),
        x: false,
    });
    let many = "x\n".repeat(2_001);
    folder.change("many", None, Some(many.as_bytes()));
    folder.change("run", known, known);
    let run = folder.dir.path().join("run");
    fs::set_permissions(run, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        folder.text(),
        [
            "binary Changed +0 -0: not text",
            "ignored Changed +0 -0: git ignored it, so capy has no copy",
            "lost Changed +0 -0: capy's copy of it is gone",
            "many New +2001 -0: too many lines to show",
            "run Changed +0 -0: can be executed now",
        ]
    );
}

#[test]
fn there_is_an_end_to_it() {
    let mut folder = Folder::new();
    let long = "x".repeat(ROOM.bytes / 2 - 10);
    for name in ["1", "2", "3"] {
        folder.change(name, None, Some(long.as_bytes()));
    }
    folder.change("4", None, Some(b"short"));
    let notes = |files: &[DiffFile]| {
        let notes = files.iter().map(|file| file.note.clone());
        notes.collect::<Vec<_>>()
    };
    let too_much = Some("too much text to show".to_string());
    assert_eq!(notes(&folder.files()), [None, None, too_much.clone(), None]);
    let mut lines = Folder::new();
    for name in 0..11 {
        lines.change(&format!("{name:02}"), None, Some(&b"\n".repeat(1_900)));
    }
    let files = lines.files();
    assert_eq!(notes(&files[9..]), [None, too_much.clone()]);
    // Without time they are only named
    let too_long = Some(TOO_LONG.to_string());
    assert_eq!(notes(&folder.within(Duration::ZERO).0), vec![too_long; 4]);
    for n in 0..MAX_FILES {
        folder.change(&format!("n{n}"), None, Some(b""));
    }
    let (files, more) = folder.within(Duration::from_secs(60));
    assert_eq!((files.len(), more), (MAX_FILES, 4));
    let (files, more) = folder.within(Duration::ZERO);
    assert_eq!((files.len(), more), (MAX_FILES, 4));
}
