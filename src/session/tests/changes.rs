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
