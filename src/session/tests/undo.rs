//! `/undo` and `/redo`: the messages. Files are in tests/undo_files.rs

use super::background::{open_gate, says, told};
use super::waiting::{Gate, png};
use super::*;
use crate::session::undo::UndoTask;
use crate::tasks::TaskState;
use crate::thread::RecordBody;

impl Harness {
    pub(super) fn preview(&self) -> UndoPreview {
        match self.client.blocking(Command::UndoPreview { turn: None }) {
            Ok(Response::Undo(preview)) => *preview,
            other => panic!("{other:?}"),
        }
    }

    /// Take back the last message. Gives back what goes into the input box
    pub(super) fn undo(&mut self) -> (String, Vec<ImageIn>) {
        let UndoPreview { turn, token, .. } = self.preview();
        match self.client.blocking(Command::UndoApply { turn, token }) {
            Ok(Response::Taken { text, images }) => (text, images),
            other => panic!("{other:?}"),
        }
    }

    pub(super) fn redo(&mut self) {
        let redone = self.client.blocking(Command::UndoRedo { undone: None });
        assert_eq!(redone, Ok(Response::Empty {}));
    }

    pub(super) fn say(&mut self, text: &str) -> Vec<Event> {
        self.send(text).unwrap();
        let events = self.turn();
        assert_eq!(ended(&events).0, Outcome::Completed, "{events:?}");
        events
    }

    fn dump(&self) -> String {
        format!("{:#?}", self.client.history())
    }

    fn undo_error(&self) -> ErrorCode {
        let preview = self.client.blocking(Command::UndoPreview { turn: None });
        preview.unwrap_err().code
    }

    fn redo_error(&self) -> ErrorCode {
        let redo = self.client.blocking(Command::UndoRedo { undone: None });
        redo.unwrap_err().code
    }
}

/// Two turns with thinking and tools, and a third one
fn thinking_turns() -> &'static Model {
    let call = |id: &str| json!({"tool_call": {"id": id, "name": "bash", "arguments": {"command": "echo hi"}}});
    let usage = json!({"usage": {"input": 100, "output": 10}});
    let lines = [
        json!({"events": [{"thinking": "first"}, call("a1"), usage]}),
        json!({"events": [{"thinking": "then"}, {"text": "One."}, usage]}),
        json!({"events": [{"thinking": "second"}, call("b1"), usage]}),
        json!({"events": [{"text": "Two."}, usage]}),
        json!({"events": [{"text": "Three."}, usage]}),
        json!({"events": [{"text": "Four."}, usage]}),
    ];
    leak(scripted::model(&script(&lines)).unwrap())
}

#[test]
fn the_conversation_is_as_it_was_before_the_message() {
    let (_dir, store) = temp_store();
    let model = thinking_turns();
    let mut h = Harness::new(in_store(model, &store));
    h.send("one").unwrap();
    let id = thread_of(&h.turn_envelopes());
    let first = h.dump();
    h.say("two");
    let second = h.dump();
    let usage = h.client.usage();

    let preview = h.preview();
    assert_eq!((preview.turn, preview.shown.as_str()), (2, "two"));
    assert_eq!(h.undo(), ("two".to_string(), Vec::new()));
    assert_eq!(h.dump(), first);
    // The money is spent
    assert_eq!(h.client.usage(), usage);
    assert_eq!(store.list().unwrap()[0].meta.turns, 1);

    // As often as there are turns
    assert_eq!(h.undo().0, "one");
    assert!(h.client.history().is_empty());
    assert_eq!(h.undo_error(), ErrorCode::NothingToUndo);
    h.redo();
    assert_eq!(h.dump(), first);
    h.redo();
    assert_eq!(h.dump(), second);
    assert_eq!(h.redo_error(), ErrorCode::NothingToUndo);
    assert_eq!(store.list().unwrap()[0].meta.turns, 2);

    // The next message goes out as if the second had never been there, and /redo is over
    h.undo();
    h.say("three");
    let third = h.dump();
    assert!(
        third.starts_with(first.trim_end_matches(['\n', ']'])),
        "{third}"
    );
    assert!(!third.contains("Two."));
    assert_eq!(h.redo_error(), ErrorCode::Stale);
    // Over a place where something was taken back already
    assert_eq!(h.undo().0, "three");
    assert_eq!(h.dump(), first);

    // And all of it after the thread is opened again
    h.close();
    let mut h = reopen(model, &store, id);
    assert_eq!(h.dump(), first);
    h.redo();
    assert_eq!(h.dump(), third);
    assert_eq!(h.client.usage().0[0].usage.input, 500);
    h.close();
    let h = reopen(model, &store, id);
    assert_eq!(h.dump(), third);
}

#[test]
fn a_reopened_thread_shows_the_same_events() {
    let (_dir, store) = temp_store();
    let model = thinking_turns();
    let mut h = Harness::new(in_store(model, &store));
    h.send("one").unwrap();
    let mut live = h.turn_envelopes();
    let id = thread_of(&live);
    h.send("two").unwrap();
    live.extend(h.turn_envelopes());
    h.undo();
    h.redo();
    h.undo();
    h.send("three").unwrap();
    live.extend(h.turn_envelopes());
    assert_eq!(
        names(&live.iter().map(|e| e.event.clone()).collect::<Vec<_>>())
            .iter()
            .filter(|name| name.starts_with("turns_"))
            .count(),
        3
    );
    h.close();
    let mut h = reopen(model, &store, id);
    let updates = std::iter::from_fn(|| h.client.updates.try_recv().ok());
    let replayed: Vec<Envelope> = updates.filter_map(Update::envelope).collect();
    assert_eq!(durable(&replayed), durable(&live));
}

#[test]
fn the_same_request_again_does_nothing_and_an_old_answer_is_refused() {
    let (_dir, store) = temp_store();
    let mut h = Harness::new(in_store(thinking_turns(), &store));
    h.say("one");
    let old = h.preview();
    h.say("two");
    let new = h.preview();
    let apply = |preview: &UndoPreview| Command::UndoApply {
        turn: preview.turn,
        token: preview.token.clone(),
    };
    let first = h.client.blocking(apply(&new));
    assert!(matches!(&first, Ok(Response::Taken { text, .. }) if text == "two"));
    // The connection broke before the answer came
    assert_eq!(h.client.blocking(apply(&new)), first);
    assert_eq!(h.client.history().len(), 4);
    // The first message is another question
    let wrong = Command::UndoApply {
        turn: old.turn,
        token: new.token.clone(),
    };
    assert_eq!(
        h.client.blocking(apply(&old)),
        Ok(Response::Taken {
            text: "one".into(),
            images: Vec::new()
        })
    );
    assert_eq!(h.client.blocking(wrong).unwrap_err().code, ErrorCode::Stale);

    let events = std::iter::from_fn(|| h.client.updates.try_recv().ok());
    let last = events
        .filter_map(Update::envelope)
        .filter_map(|e| e.seq)
        .last();
    let last = last.unwrap();
    let redo = Command::UndoRedo { undone: Some(last) };
    assert_eq!(h.client.blocking(redo.clone()), Ok(Response::Empty {}));
    assert_eq!(h.client.blocking(redo), Ok(Response::Empty {}));
    // Only one of the two is back
    assert_eq!(h.client.history().len(), 4);
}

#[test]
fn not_while_capy_works() {
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"text": "slow"}, {"pause_ms": 60_000}]}),
    ]));
    assert_eq!(h.undo_error(), ErrorCode::NothingToUndo);
    h.send("one").unwrap();
    h.until(|event| matches!(event, Event::TextDelta { .. }));
    assert_eq!(h.undo_error(), ErrorCode::Busy);
    assert_eq!(h.redo_error(), ErrorCode::Busy);
    h.client.blocking(Command::TurnCancel).unwrap();
    // A thread that isn't saved can do it too
    assert_eq!(h.undo().0, "one");
    assert!(h.client.history().is_empty());
    h.redo();
    assert_eq!(h.client.history().len(), 1);
}

#[test]
fn a_steer_and_its_images_come_back_with_the_message() {
    let gate = Gate::new();
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [
            {"text": "Looking."},
            {"wait_for_file": gate.path()},
            {"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": "echo hi"}}},
        ]}),
        says("Sure."),
    ]));
    let image = ImageIn {
        mime: "image/png".into(),
        data: png(),
        width: 1,
        height: 1,
    };
    let with_image = |text: &str| TurnSend {
        images: vec![image.clone()],
        ..TurnSend::text(text)
    };
    h.client
        .blocking(Command::TurnSend(with_image("look")))
        .unwrap();
    h.until(|event| matches!(event, Event::TextDelta { .. }));
    h.client
        .blocking(Command::TurnSteer(with_image("and here")))
        .unwrap();
    gate.open();
    h.turn();
    assert_eq!(h.client.history().len(), 5);
    let (text, images) = h.undo();
    assert_eq!(text, "look\nand here");
    assert_eq!(images, [image.clone(), image]);
    assert!(h.client.history().is_empty());
}

#[test]
fn a_compaction_goes_with_its_turn() {
    let (_dir, store) = temp_store();
    let long = |start: &str| format!("{start} {}", "and so on ".repeat(1_200));
    let talk = |text: &str| json!({"events": [{"text": long(text)}, {"usage": {"input": 9_000, "output": 1_000}}]});
    let model = leak(
        scripted::model(&script(&[
            talk("One"),
            talk("Two"),
            json!({"events": [{"text": "## Goal\nCount"}, {"usage": {"input": 100, "output": 50}}]}),
            talk("Three"),
            talk("Four"),
        ]))
        .unwrap(),
    );
    let mut h = Harness::new(in_store(model, &store));
    h.send("one").unwrap();
    let id = thread_of(&h.turn_envelopes());
    let first = h.dump();
    h.say("two");
    let second = h.dump();
    h.client
        .blocking(Command::ThreadCompact { focus: None })
        .unwrap();
    h.turn();
    let compacted = h.dump();
    assert!(compacted.contains("## Goal") && h.client.history().len() == 1);
    h.say("three");
    // Only the message after it goes
    h.undo();
    assert_eq!(h.dump(), compacted);
    // /compact is no message: what goes is the last one that the user wrote
    assert_eq!(h.undo().0, "two");
    assert_eq!(h.dump(), first);
    h.redo();
    assert_eq!(h.dump(), compacted);
    h.undo();
    // What comes next isn't told of a summary that isn't there
    h.say("four");
    assert!(!h.dump().contains("## Goal"));
    assert_ne!(h.dump(), second);
    let live = h.dump();
    h.close();
    assert_eq!(reopen(model, &store, id).dump(), live);
}

fn background(id: &str, command: &str) -> serde_json::Value {
    let arguments = json!({"command": command, "background": true});
    json!({"events": [{"tool_call": {"id": id, "name": "bash", "arguments": arguments}}]})
}

fn until(file: &std::path::Path) -> String {
    format!(
        "until [ -e {} ]; do sleep 0.02; done; echo end",
        file.display()
    )
}

#[test]
fn a_task_of_that_turn_is_stopped_and_one_from_before_is_told_again() {
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    let (_dir, store) = temp_store();
    let model = leak(
        scripted::model(&script(&[
            background("c1", &until(&gate)),
            says("It runs."),
            background("c2", "sleep 600"),
            json!({"events": [{"text": "Another."}]}),
            says("The first one ended."),
            json!({"expect": {"last_user_text": "go on"}, "events": [{"text": "Yes."}]}),
        ]))
        .unwrap(),
    );
    let mut h = Harness::new(in_store(model, &store));
    h.send("start it").unwrap();
    let id = thread_of(&h.turn_envelopes());
    h.say("another");
    open_gate(&gate);
    // Its end starts a turn, which belongs to the message before it
    let events = h.end_of_turn(3);
    assert_eq!(told(&events), [(3, vec![1])]);
    let preview = h.preview();
    assert_eq!(preview.turn, 2);
    assert_eq!(
        preview.tasks,
        [UndoTask {
            id: 2,
            command: "sleep 600".into(),
            agent: false
        }]
    );
    assert_eq!(h.undo().0, "another");
    let running = h.tasks();
    assert!(
        running.iter().all(|task| task.state != TaskState::Running),
        "{running:?}"
    );
    // The model never heard of the second task, and hears of the first one with the next message
    assert!(!h.dump().contains("sleep 600"));
    h.stays_idle();
    h.close();
    let mut h = reopen(model, &store, id);
    h.client.drain();
    let events = h.say("go on");
    assert_eq!(told(&events), [(4, vec![1])]);
    let history = h.dump();
    assert!(
        history.contains("Background task 1 finished") && !history.contains("task 2"),
        "{history}"
    );
}

#[test]
fn a_crash_between_the_two_records_leaves_the_conversation_whole() {
    let (_dir, store) = temp_store();
    let model = thinking_turns();
    let mut h = Harness::new(in_store(model, &store));
    h.send("one").unwrap();
    let id = thread_of(&h.turn_envelopes());
    let first = h.dump();
    h.say("two");
    let second = h.dump();
    h.undo();
    h.close();
    let file = store.home().journal_file(id);
    let whole = std::fs::read(&file).unwrap();
    let end_of = |lines: usize| {
        let ends = whole.iter().enumerate().filter(|(_, b)| **b == b'\n');
        ends.map(|(at, _)| at + 1).nth(lines - 1).unwrap()
    };
    let lines = whole.iter().filter(|b| **b == b'\n').count();
    // Without the undo, with half of it, with the note alone, with the note and half of the undo
    let cuts = [
        end_of(lines - 2),
        end_of(lines - 2) + 30,
        end_of(lines - 1),
        end_of(lines - 1) + 30,
    ];
    for cut in cuts {
        std::fs::write(&file, &whole[..cut]).unwrap();
        let mut h = reopen(model, &store, id);
        assert_eq!(h.dump(), second, "cut at {cut} of {}", whole.len());
        h.undo();
        assert_eq!(h.dump(), first);
        h.close();
        let h = reopen(model, &store, id);
        assert_eq!(h.dump(), first);
        h.close();
    }
}

#[test]
fn an_older_capy_finds_a_note_it_can_read() {
    let (_dir, store) = temp_store();
    let mut h = Harness::new(in_store(thinking_turns(), &store));
    h.send("one").unwrap();
    let id = thread_of(&h.turn_envelopes());
    h.undo();
    h.close();
    let resume = open(&store, id).unwrap();
    let note = resume
        .opened
        .records
        .iter()
        .rev()
        .find_map(|record| match &record.body {
            RecordBody::UserMessage(message) if message.note => Some(message.clone()),
            _ => None,
        });
    let note = note.unwrap();
    assert_eq!(note.turn, 1);
    assert_eq!(note.shown, "(capy) Taken back from “one” on");
    let types = record_types(&store, id);
    assert_eq!(types[types.len() - 2..], ["user_message", "turns_undone"]);
}

#[test]
fn the_title_is_the_first_message_that_is_left() {
    let (_dir, store) = temp_store();
    let mut h = Harness::new(in_store(thinking_turns(), &store));
    let title = |store: &ThreadStore| store.list().unwrap()[0].meta.title.clone();
    h.say("first");
    h.undo();
    assert_eq!(title(&store), "first");
    h.say("better");
    assert_eq!(title(&store), "better");
}
