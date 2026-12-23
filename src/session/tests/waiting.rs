//! turn.steer, turn.queue and what becomes of the messages in every way a turn can end

use super::*;
use crate::session::{WaitMode, WaitingMessage};

fn steer(text: &str) -> Command {
    Command::TurnSteer(TurnSend::text(text))
}

fn queue(text: &str) -> Command {
    Command::TurnQueue(TurnSend::text(text))
}

fn waiting(id: u64) -> CommandResult {
    Ok(Response::Waiting { waiting: id })
}

fn taken(text: &str) -> CommandResult {
    Ok(Response::Taken {
        text: text.into(),
        images: Vec::new(),
    })
}

/// The user messages among these events, as (turn, text)
fn said(events: &[Event]) -> Vec<(u64, String)> {
    let said = events.iter().filter_map(|event| match event {
        Event::UserMessage { turn, shown, .. } => Some((*turn, shown.clone())),
        _ => None,
    });
    said.collect()
}

fn ends(events: &[Event]) -> Vec<Outcome> {
    let ends = events.iter().filter_map(|event| match event {
        Event::TurnEnded { outcome, .. } => Some(*outcome),
        _ => None,
    });
    ends.collect()
}

impl Harness {
    fn list(&self) -> Vec<WaitingMessage> {
        match self.client.blocking(Command::QueueList) {
            Ok(Response::Queue { messages }) => messages,
            other => panic!("{other:?}"),
        }
    }

    fn take(&self, id: u64) -> CommandResult {
        self.client.blocking(Command::QueueTake { id })
    }

    /// Events up to the end of turn number `last`
    fn turns(&mut self, last: u64) -> Vec<Event> {
        self.until(|event| matches!(event, Event::TurnEnded { turn, .. } if *turn == last))
    }
}

pub(super) fn png() -> String {
    use base64::Engine as _;
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbaImage::new(1, 1)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    base64::engine::general_purpose::STANDARD.encode(bytes.into_inner())
}

/// A file that makes the scripted model go on once it exists
pub(super) struct Gate(tempfile::TempDir);

impl Gate {
    pub fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    pub fn path(&self) -> std::path::PathBuf {
        self.0.path().join("open")
    }

    pub fn open(&self) {
        std::fs::write(self.path(), "").unwrap();
    }
}

fn text_seen(event: &Event) -> bool {
    matches!(event, Event::TextDelta { .. })
}

#[test]
fn a_steer_is_in_the_next_request_after_the_tool_results() {
    let gate = Gate::new();
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [
            {"text": "Looking."},
            {"wait_for_file": gate.path()},
            {"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": "echo hi"}}},
        ]}),
        // question, reply, result, two steers
        json!({"expect": {"tool_results": ["c1"], "messages": 5, "last_user_text": "and be brief"},
               "events": [{"text": "Sure."}]}),
    ]));
    h.send("look").unwrap();
    h.until(text_seen);
    assert_eq!(h.client.blocking(steer("only the names")), waiting(1));
    assert_eq!(h.client.blocking(steer("and be brief")), waiting(2));
    assert_eq!(h.list().len(), 2);
    gate.open();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    let expected = [(1, "only the names".into()), (1, "and be brief".into())];
    assert_eq!(said(&events), expected);
    let at = |name: &str| names(&events).iter().rposition(|n| n == name).unwrap();
    assert!(at("tool_result") < at("user_message") && at("user_message") < at("request_started"));
    assert!(h.list().is_empty());
    assert_eq!(h.take(1).unwrap_err().code, ErrorCode::Stale);
}

#[test]
fn a_steer_that_comes_too_late_starts_the_next_turn_and_the_queue_follows_in_order() {
    let gate = Gate::new();
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"text": "Almost"}, {"wait_for_file": gate.path()}, {"text": " done."}]}),
        json!({"expect": {"messages": 4, "last_user_text": "steer 2"}, "events": [{"text": "Ok."}]}),
        json!({"expect": {"messages": 6, "last_user_text": "queued 1"}, "events": [{"text": "Ok."}]}),
        json!({"expect": {"messages": 8, "last_user_text": "queued 2"}, "events": [{"text": "Ok."}]}),
    ]));
    h.send("go").unwrap();
    h.until(text_seen);
    for command in [
        queue("queued 1"),
        steer("steer 1"),
        queue("queued 2"),
        steer("steer 2"),
    ] {
        h.client.blocking(command).unwrap();
    }
    let shown: Vec<_> = h.list().into_iter().map(|m| (m.id, m.shown)).collect();
    let order = [
        (2, "steer 1"),
        (4, "steer 2"),
        (1, "queued 1"),
        (3, "queued 2"),
    ];
    assert_eq!(shown, order.map(|(id, text)| (id, text.to_string())));
    gate.open();
    let events = h.turns(4);
    assert_eq!(
        said(&events),
        [
            (2, "steer 1"),
            (2, "steer 2"),
            (3, "queued 1"),
            (4, "queued 2")
        ]
        .map(|(turn, text)| (turn, text.to_string()))
    );
    assert_eq!(ends(&events), [Outcome::Completed; 4]);
    assert!(h.list().is_empty());
    assert_eq!(h.client.state(), State::Idle);
}

#[test]
fn when_idle_both_are_a_normal_message() {
    let reply = json!({"events": [{"text": "Ok."}]});
    let (mut h, _) = Harness::scripted(&script(&[reply.clone(), reply]));
    let first = h.client.blocking(steer("a"));
    assert_eq!(first, Ok(Response::Turn { turn: 1 }));
    h.turn();
    let second = h.client.blocking(queue("b"));
    assert_eq!(second, Ok(Response::Turn { turn: 2 }));
    h.turn();
}

#[test]
fn a_message_can_be_taken_back_once_and_the_answer_repeated() {
    let gate = Gate::new();
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"text": "a"}, {"wait_for_file": gate.path()}]}),
        json!({"expect": {"last_user_text": "one"}, "events": [{"text": "Ok."}]}),
    ]));
    h.send("go").unwrap();
    h.until(text_seen);
    h.client.blocking(queue("one")).unwrap();
    let long = "x".repeat(5000);
    h.client.blocking(queue(&long)).unwrap();
    // The list has the beginning, taking it back gives all of it
    assert!(h.list()[1].shown.chars().count() < 2100);
    assert_eq!(h.take(2), taken(&long));
    assert_eq!(h.take(2), taken(&long));
    assert_eq!(h.take(7).unwrap_err().code, ErrorCode::Stale);
    gate.open();
    assert_eq!(said(&h.turns(2)), [(2, "one".to_string())]);
    assert_eq!(h.client.state(), State::Idle);
}

#[test]
fn a_message_sent_twice_arrives_once() {
    let gate = Gate::new();
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"text": "a"}, {"wait_for_file": gate.path()}]}),
        json!({"events": [{"text": "Ok."}]}),
    ]));
    h.send("go").unwrap();
    h.until(text_seen);
    let again = Command::TurnQueue(TurnSend {
        client_msg_id: Some("m1".into()),
        ..TurnSend::text("one")
    });
    assert_eq!(h.client.blocking(again.clone()), waiting(1));
    assert_eq!(h.client.blocking(again.clone()), waiting(1));
    assert_eq!(h.list().len(), 1);
    gate.open();
    h.turns(2);
    // It was sent by now: this is its turn
    let sent = h.client.blocking(again);
    assert_eq!(sent, Ok(Response::Turn { turn: 2 }));
    assert_eq!(h.client.state(), State::Idle);
}

#[test]
fn a_cancelled_turn_hands_its_messages_back() {
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"text": "a"}, {"pause_ms": 60000}]}),
        json!({"expect": {"last_user_text": "something else"}, "events": [{"text": "Ok."}]}),
    ]));
    h.send("go").unwrap();
    h.until(text_seen);
    h.client.blocking(steer("s")).unwrap();
    h.client.blocking(queue("q")).unwrap();
    h.client.blocking(Command::TurnCancel).unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Cancelled, None));
    assert_eq!(said(&events), []);
    let held = |id, mode, shown: &str| WaitingMessage {
        id,
        mode,
        shown: shown.into(),
        held: true,
    };
    let both = [held(1, WaitMode::Steer, "s"), held(2, WaitMode::Queue, "q")];
    assert_eq!(h.list(), both);
    let told = h.until(|event| matches!(event, Event::QueueChanged { .. }));
    let changed = Event::QueueChanged {
        messages: both.to_vec(),
    };
    assert_eq!(told.last(), Some(&changed));
    // They aren't sent after the next turn either
    h.send("something else").unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
    assert_eq!(h.client.state(), State::Idle);
    assert_eq!(h.take(1), taken("s"));
    assert_eq!(h.take(2), taken("q"));
    assert!(h.list().is_empty());
}

#[test]
fn a_failed_turn_hands_its_messages_back() {
    let gate = Gate::new();
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"text": "a"}, {"wait_for_file": gate.path()}], "error": {"message": "boom"}}),
    ]));
    h.send("go").unwrap();
    h.until(text_seen);
    h.client.blocking(queue("q")).unwrap();
    gate.open();
    assert_eq!(ended(&h.turn()).0, Outcome::Failed);
    assert!(h.list()[0].held);
    assert_eq!(h.client.state(), State::Idle);
}

/// Whatever comes first, the end of a turn, a cancel or a steer: every message is either in the conversation or
/// handed back, never both and never neither
#[test]
fn no_message_is_lost_or_sent_twice_in_a_race() {
    for pause in [0, 1, 2, 5, 10, 20, 40] {
        let slow = json!({"events": [{"text": "a"}, {"pause_ms": 10}, {"text": "b"}]});
        let lines = vec![slow; 12];
        let (mut h, _) = Harness::scripted(&script(&lines));
        h.send("go").unwrap();
        for text in ["s1", "s2"] {
            h.client.blocking(steer(text)).unwrap();
            h.client.blocking(queue(&text.replace('s', "q"))).unwrap();
            std::thread::sleep(Duration::from_millis(pause));
        }
        h.client.blocking(Command::TurnCancel).unwrap();
        assert_eq!(h.client.state(), State::Idle);
        let mut all: Vec<String> = said(&h.client.drain())
            .into_iter()
            .map(|(_, text)| text)
            .filter(|text| text != "go")
            .collect();
        let left = h.list();
        assert!(left.iter().all(|message| message.held));
        all.extend(left.into_iter().map(|message| message.shown));
        all.sort();
        assert_eq!(all, ["q1", "q2", "s1", "s2"], "after {pause} ms");
    }
}

#[test]
fn messages_outlive_the_process_and_come_back_held() {
    let (_dir, store) = temp_store();
    let model = leak(
        scripted::model(&script(&[
            json!({"events": [{"text": "a"}, {"pause_ms": 60000}]}),
        ]))
        .unwrap(),
    );
    let mut h = Harness::new(in_store(model, &store));
    h.send("go").unwrap();
    let id = thread_of(&h.client.drain_envelopes());
    let png = ImageIn {
        mime: "image/png".into(),
        data: png(),
        width: 1,
        height: 1,
    };
    let picture = TurnSend {
        images: vec![png.clone()],
        ..TurnSend::text("look")
    };
    h.client.blocking(Command::TurnQueue(picture)).unwrap();
    h.client.blocking(steer("gone")).unwrap();
    h.client.blocking(steer("s")).unwrap();
    h.take(2).unwrap();
    h.crash();

    let mut h = reopen(model, &store, id);
    let list = h.list();
    assert_eq!(list.iter().map(|m| m.id).collect::<Vec<_>>(), [3, 1]);
    assert!(list.iter().all(|message| message.held));
    let back = Response::Taken {
        text: "look".into(),
        images: vec![png],
    };
    assert_eq!(h.take(1), Ok(back));
    // Old and new events agree: nothing of this was part of the conversation
    assert_eq!(said(&h.client.drain()), [(1, "go".to_string())]);
}
