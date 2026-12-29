//! `/diff`, through real turns

use super::background::says;
use super::undo_files::{Project, call, reply};
use super::waiting::Gate;
use super::*;
use crate::session::Diff;
use crate::undo::diff::Now;

impl Harness {
    fn diff(&self, all: bool) -> Result<Diff, String> {
        match self.client.blocking(Command::DiffGet { all }) {
            Ok(Response::Diff { diff }) => Ok(*diff),
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(e.message),
        }
    }
}

/// Its lines that came, and that went
type File = (String, Now, u64, u64);

/// Since when, and each file with its lines
fn shown(diff: Result<Diff, String>) -> (Option<String>, Vec<File>) {
    let diff = diff.unwrap();
    let files = diff.files.into_iter();
    let files = files.map(|file| (file.path, file.how, file.added, file.removed));
    (diff.since, files.collect())
}

fn file(path: &str, how: Now, added: u64, removed: u64) -> File {
    (path.into(), how, added, removed)
}

fn run(command: &str) -> serde_json::Value {
    call("bash", json!({"command": command}))
}

#[test]
fn it_goes_back_to_the_last_turn_that_changed_something() {
    let p = Project::new();
    p.put("a", "1\n");
    p.put("b", "1\n");
    let (mut h, model) = p.start(&[
        says("Hello."),
        reply(&[p.write("a", "1\n2\n")]),
        says("One."),
        reply(&[run("rm b; echo x > c; echo 3 >> a")]),
        says("Two."),
        reply(&[run("cat a")]),
        says("Three."),
    ]);
    let nothing = Err("Nothing changed in this thread yet".to_string());
    assert_eq!(h.diff(false), nothing);
    let say = |h: &mut Harness, text: &str| {
        h.send(text).unwrap();
        h.turn();
    };
    say(&mut h, "hello");
    assert_eq!(h.diff(true), nothing);
    say(&mut h, "the first");
    say(&mut h, "the second");
    say(&mut h, "only look");
    let last = [
        file("a", Now::Changed, 1, 0),
        file("b", Now::Deleted, 0, 1),
        file("c", Now::New, 1, 0),
    ];
    let of_all = [
        file("a", Now::Changed, 2, 0),
        last[1].clone(),
        last[2].clone(),
    ];
    assert_eq!(
        shown(h.diff(false)),
        (Some("the second".into()), last.to_vec())
    );
    assert_eq!(shown(h.diff(true)), (None, of_all.to_vec()));
    // Opened again it says the same
    let id = p.id();
    h.close();
    let h = p.reopen(model, id);
    assert_eq!(
        shown(h.diff(false)),
        (Some("the second".into()), last.to_vec())
    );
    // What the user does since is in it, in the files that capy changed
    p.put("a", "1\n2\n");
    p.put("mine", "1\n");
    assert_eq!(shown(h.diff(false)).1, last[1..]);
}

#[test]
fn a_turn_that_was_taken_back_isnt_the_last() {
    let p = Project::new();
    let (mut h, _) = p.start(&[
        reply(&[p.write("a", "1\n")]),
        says("One."),
        reply(&[p.write("a", "2\n"), p.write("b", "2\n")]),
        says("Two."),
    ]);
    for text in ["first", "second"] {
        h.send(text).unwrap();
        h.turn();
    }
    h.undo();
    let first = (Some("first".into()), vec![file("a", Now::New, 1, 0)]);
    assert_eq!(shown(h.diff(false)), first);
    h.undo();
    assert!(h.diff(false).is_err());
}

#[test]
fn it_works_during_a_reply() {
    let p = Project::new();
    let gate = Gate::new();
    let (mut h, _) = p.start(&[
        reply(&[p.write("a", "1\n")]),
        json!({"events": [{"text": "Now."}, {"wait_for_file": gate.path()}]}),
    ]);
    h.send("go").unwrap();
    h.until(|event| matches!(event, Event::TextDelta { .. }));
    let now = (Some("go".into()), vec![file("a", Now::New, 1, 0)]);
    assert_eq!(shown(h.diff(false)), now);
    gate.open();
    h.turn();
}

#[test]
fn it_says_why_it_knows_nothing() {
    let p = Project::new();
    let model =
        leak(scripted::model(&script(&[reply(&[run("echo 1 > a")]), says("Done.")])).unwrap());
    let mut config = p.config(model);
    config.store = None;
    let mut h = Harness::new(config);
    h.send("go").unwrap();
    h.turn();
    let why = "Can't show what changed: this thread isn't saved";
    assert_eq!(h.diff(false), Err(why.into()));
}
