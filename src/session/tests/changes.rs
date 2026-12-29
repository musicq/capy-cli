//! What a turn changed, through real turns

use super::background::says;
use super::undo_files::{Project, call, reply};
use super::*;
use crate::thread::journal::Changes;

fn run(command: &str) -> serde_json::Value {
    call("bash", json!({"command": command}))
}

fn changed(events: &[Event]) -> Option<Changes> {
    match events.last() {
        Some(Event::TurnEnded { changes, .. }) => changes.as_deref().cloned(),
        other => panic!("the turn didn't end: {other:?}"),
    }
}

/// Files, and lines that were added and removed
fn numbers(events: &[Event]) -> Option<(usize, u64, u64)> {
    changed(events).map(|changes| (changes.files, changes.added, changes.removed))
}

impl Harness {
    fn ask(&mut self, text: &str) -> Vec<Event> {
        self.send(text).unwrap();
        self.turn()
    }
}

#[test]
fn a_turn_ends_with_what_it_changed() {
    let p = Project::new();
    p.put("a.rs", "one\ntwo\n");
    p.put("gone.rs", "1\n2\n3\n");
    let (mut h, model) = p.start(&[
        reply(&[p.edit("a.rs", "two", "2\n3"), p.write("new.rs", "x\n")]),
        reply(&[run("rm gone.rs; echo y >> new.rs")]),
        says("Done."),
        reply(&[run("cat a.rs")]),
        says("It is fine."),
        reply(&[p.write("a.rs", "one\n")]),
        reply(&[p.write("a.rs", "one\n2\n3\n")]),
        says("As before."),
    ]);
    let events = h.ask("change them");
    assert_eq!(numbers(&events), Some((3, 4, 4)));
    assert!(!changed(&events).unwrap().at_least);
    // One that only looks has none, nor one that ends where it began
    assert_eq!(numbers(&h.ask("look")), None);
    assert_eq!(numbers(&h.ask("there and back")), None);
    // Whoever opens the thread again sees the same
    let id = p.id();
    h.close();
    let mut h = p.reopen(model, id);
    let replay = h.client.drain();
    let ends = replay.iter().filter_map(|event| match event {
        Event::TurnEnded { changes, .. } => Some(changes.as_ref().map(|c| c.files)),
        _ => None,
    });
    assert_eq!(ends.collect::<Vec<_>>(), [Some(3), None, None]);
}

#[test]
fn a_turn_that_was_cancelled_or_failed_has_its_changes_too() {
    let p = Project::new();
    let (mut h, _) = p.start(&[
        reply(&[p.write("a", "1\n")]),
        reply(&[run("echo 2 >> a; echo ready; sleep 1000")]),
        reply(&[p.write("b", "1\n")]),
        json!({"error": {"status": 403, "message": "no"}}),
    ]);
    h.send("go").unwrap();
    h.until(|event| matches!(event, Event::ToolStarted { .. }));
    h.until(|event| matches!(event, Event::ToolStarted { .. }));
    let is_written = || p.text("a").as_deref() == Some("1\n2\n");
    crate::shell::tests::eventually("it wrote", is_written);
    h.client.blocking(Command::TurnCancel).unwrap();
    let events = h.turn();
    assert_eq!(ended(&events).0, Outcome::Cancelled);
    assert_eq!(numbers(&events), Some((1, 2, 0)));
    let events = h.ask("again");
    assert_eq!(ended(&events).0, Outcome::Failed);
    assert_eq!(numbers(&events), Some((1, 1, 0)));
}

/// The check as the row has it: `cargo test true`
fn checked(events: &[Event]) -> Option<String> {
    let check = changed(events)?.check?;
    let ok = match check.ok {
        Some(ok) => ok.to_string(),
        None if check.running => "running".into(),
        None => "?".into(),
    };
    let itself = if check.changed_files { " itself" } else { "" };
    Some(format!("{} {ok}{itself}", check.command))
}

/// Each turn changes a file, and then this happens
fn after_a_change(then: &[&str]) -> Vec<Option<String>> {
    let p = Project::new();
    p.put("test.sh", "exit \"${1:-0}\"\n");
    p.put(
        "snapshot-test.sh",
        "date > snapshot; echo $RANDOM$RANDOM >> snapshot\n",
    );
    // More than the journal lists
    p.put(
        "report-test.sh",
        "mkdir -p out; for n in $(seq 1100); do echo $RANDOM$RANDOM > out/$n; done\n",
    );
    let mut lines = Vec::new();
    for (n, commands) in then.iter().enumerate() {
        lines.push(reply(&[p.write("a", &format!("{n}\n"))]));
        lines.extend(commands.split('\n').map(|command| reply(&[run(command)])));
        lines.push(says("ok"));
    }
    let (mut h, _) = p.start(&lines);
    then.iter().map(|_| checked(&h.ask("go"))).collect()
}

#[test]
fn the_check_is_the_last_one_after_the_last_change_of_something_else() {
    let told = |text: &str| Some(text.to_string());
    let found = after_a_change(&[
        "ls",
        "bash test.sh",
        "bash test.sh 3",
        "cd . && bash test.sh 2>&1 | tail -3",
        "bash test.sh 3 2>&1 | tail -3",
        "bash test.sh 3; true",
        "bash test.sh 3\nbash test.sh\nls",
        "bash test.sh\necho x > b",
        "bash snapshot-test.sh",
        // Now the file is there already
        "bash snapshot-test.sh",
        "bash snapshot-test.sh && exit 3",
        "bash snapshot-test.sh && rm snapshot",
        "bash snapshot-test.sh\nls",
        "bash snapshot-test.sh\necho x > c",
        "bash snapshot-test.sh\nbash test.sh",
        "bash report-test.sh",
        "bash report-test.sh",
        "bash test.sh; kill -9 $$",
    ]);
    let expected = [
        None,
        told("bash test.sh true"),
        told("bash test.sh 3 false"),
        told("bash test.sh true"),
        told("bash test.sh 3 false"),
        told("bash test.sh 3 ?"),
        told("bash test.sh true"),
        None,
        told("bash snapshot-test.sh true"),
        told("bash snapshot-test.sh true itself"),
        told("bash snapshot-test.sh false itself"),
        told("bash snapshot-test.sh true itself"),
        told("bash snapshot-test.sh true"),
        None,
        told("bash test.sh true"),
        told("bash report-test.sh true"),
        told("bash report-test.sh true itself"),
        told("bash test.sh false"),
    ];
    assert_eq!(found, expected);
}

#[test]
fn a_check_before_the_change_says_nothing() {
    let p = Project::new();
    p.put("test.sh", "");
    let (mut h, _) = p.start(&[
        reply(&[run("bash test.sh")]),
        reply(&[p.write("a", "1\n")]),
        says("ok"),
    ]);
    let events = h.ask("go");
    assert_eq!(numbers(&events), Some((1, 1, 0)));
    assert_eq!(checked(&events), None);
}

#[test]
fn a_check_in_the_background_runs_until_it_ends() {
    let p = Project::new();
    p.put("test.sh", "until [ -e go ]; do sleep 0.02; done; exit 3\n");
    let gate = p.path("gate");
    let background = |command: &str| call("bash", json!({"command": command, "background": true}));
    let model = scripted::model(&script(&[
        reply(&[p.write("a", "1\n")]),
        reply(&[background("bash test.sh")]),
        says("It runs."),
        // The next turn begins by itself, with the news
        says("It failed."),
        reply(&[p.write("a", "2\n")]),
        reply(&[background("bash test.sh | cat; true")]),
        json!({"events": [{"wait_for_file": gate}, {"text": "ok"}]}),
    ]));
    let mut config = p.config(leak(model.unwrap()));
    // The other way has no background
    config.approval = ApprovalPolicy::Ask;
    let mut h = Harness::new(config);
    assert_eq!(
        checked(&h.ask("go")).as_deref(),
        Some("bash test.sh running")
    );
    p.put("go", "");
    assert_eq!(numbers(&h.turn()), None);
    h.send("again").unwrap();
    h.until(|event| matches!(event, Event::TaskEnded { .. }));
    p.put("gate", "");
    assert_eq!(checked(&h.turn()).as_deref(), Some("bash test.sh ?"));
}
