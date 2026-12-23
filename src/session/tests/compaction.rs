//! Compaction: what the model is asked, what it has afterwards, and what is left when it doesn't work

use super::waiting::{Gate, png};
use super::*;
use crate::compact::Trigger;

const SUMMARY: &str = "## Goal\nCount to three\n\n## Next step\nSay four";

fn compact() -> Command {
    Command::ThreadCompact { focus: None }
}

/// A reply long enough to be worth a compaction
fn long(start: &str) -> String {
    format!("{start} {}", "and so on ".repeat(1_200))
}

fn talk(text: &str) -> serde_json::Value {
    json!({"events": [{"text": long(text)}, {"usage": {"input": 9_000, "output": 1_000}}]})
}

fn summary() -> serde_json::Value {
    json!({"expect": {"last_user_contains": "## Facts to keep"},
           "events": [{"text": SUMMARY}, {"usage": {"input": 100, "cache_read": 10_000, "output": 50}}]})
}

/// The text of the message at this place in the history
fn text_at(history: &[Message], at: usize) -> String {
    let Message::User(content) = &history[at] else {
        panic!("message {at} isn't the user's");
    };
    content
        .iter()
        .filter_map(|part| match part {
            UserContent::Text(text) => Some(text.as_str()),
            UserContent::Image { .. } => None,
        })
        .collect()
}

fn compacted(events: &[Event]) -> (Trigger, Option<String>, String, u64, u64) {
    let found = events.iter().find_map(|event| match event {
        Event::Compacted {
            trigger,
            focus,
            summary,
            tokens_before,
            tokens_after,
        } => Some((
            *trigger,
            focus.clone(),
            summary.clone(),
            *tokens_before,
            *tokens_after,
        )),
        _ => None,
    });
    found.expect("a compacted event")
}

fn same(a: &[Message], b: &[Message]) {
    assert_eq!(format!("{a:#?}"), format!("{b:#?}"));
}

#[test]
fn the_summary_replaces_the_conversation() {
    let (mut h, model) = Harness::scripted(&script(&[
        talk("one"),
        // The conversation as it is, and the instructions
        json!({"expect": {"messages": 3, "last_user_contains": "special care of this: the numbers",
                          "tools": ["bash"], "max_tokens": 32_000},
               "events": [{"thinking": "hm"}, {"text": format!("Here it is:\n{SUMMARY}")},
                          {"usage": {"input": 100, "cache_read": 10_000, "output": 50}}]}),
        json!({"expect": {"messages": 2, "last_user_text": "go on"}, "events": [{"text": "four"}]}),
    ]));
    h.send("count").unwrap();
    h.turn();
    let focus = Some("the numbers".to_string());
    let command = Command::ThreadCompact { focus };
    assert_eq!(h.client.blocking(command), Ok(Response::Turn { turn: 2 }));
    let events = h.turn();
    assert_eq!(
        names(&events),
        [
            "turn_started",
            "compaction_started",
            "usage",
            "compacted",
            "turn_ended"
        ]
    );
    assert!(matches!(
        &events[0],
        Event::TurnStarted {
            kind: Some(TurnKind::Compact),
            ..
        }
    ));
    assert_eq!(ended(&events), (Outcome::Completed, None));
    let (trigger, focus, summary, before, after) = compacted(&events);
    assert_eq!(
        (trigger, focus.as_deref()),
        (Trigger::Manual, Some("the numbers"))
    );
    assert_eq!(summary, SUMMARY);
    // What the last request used, and an estimate
    assert_eq!(before, 10_000);
    assert!(after > 100);

    let history = h.client.history();
    assert_eq!(history.len(), 1);
    let checkpoint = text_at(&history, 0);
    for part in [
        SUMMARY,
        "<user_message>\ncount\n",
        "[Assistant]\none and so on",
    ] {
        assert!(checkpoint.contains(part), "{checkpoint}");
    }
    assert!(!checkpoint.contains("in the middle of the work"));

    h.send("go on").unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
    assert_eq!(scripted::consumed(model), 3);
}

#[test]
fn a_second_compaction_updates_the_first() {
    let (mut h, _) = Harness::scripted(&script(&[
        talk("one"),
        summary(),
        talk("two"),
        json!({"expect": {"messages": 4, "last_user_contains": "an earlier summary"},
               "events": [{"text": "## Goal\nCount to nine"}]}),
    ]));
    h.send("first words").unwrap();
    h.turn();
    h.client.blocking(compact()).unwrap();
    h.turn();
    h.send("second words").unwrap();
    h.turn();
    h.client.blocking(compact()).unwrap();
    assert_eq!(ended(&h.turn()).0, Outcome::Completed);
    let history = h.client.history();
    assert_eq!(history.len(), 1);
    let checkpoint = text_at(&history, 0);
    // The user's words from before the first one are still there; its summary isn't
    assert!(checkpoint.contains("first words") && checkpoint.contains("second words"));
    assert!(checkpoint.contains("Count to nine") && !checkpoint.contains("Count to three"));
    assert!(checkpoint.contains("two and so on") && !checkpoint.contains("one and so on"));
}

#[test]
fn a_reopened_thread_has_the_same_history() {
    let (_dir, store) = temp_store();
    let model = leak(
        scripted::model(&script(&[
            talk("one"),
            summary(),
            talk("two"),
            json!({"expect": {"messages": 4, "last_user_text": "three"}, "events": [{"text": "ok"}]}),
        ]))
        .unwrap(),
    );
    let mut h = Harness::new(in_store(model, &store));
    h.send("start").unwrap();
    let mut live = h.turn_envelopes();
    let id = thread_of(&live);
    h.client.blocking(compact()).unwrap();
    live.extend(h.turn_envelopes());
    h.send("two").unwrap();
    live.extend(h.turn_envelopes());
    let history = h.client.history();
    assert_eq!(history.len(), 3);
    h.close();

    let mut h = reopen(model, &store, id);
    same(&h.client.history(), &history);
    // The screen gets everything, with the compaction at its place
    let replayed: Vec<Envelope> = (0..durable(&live).len())
        .map(|_| h.next_envelope())
        .collect();
    assert_eq!(replayed, durable(&live));
    h.send("three").unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
    // `/compact` isn't one of the thread's turns
    assert_eq!(store.meta(id).unwrap().turns, 3);
}

#[test]
fn messages_without_an_answer_stay_as_they_are() {
    let gate = Gate::new();
    let (_dir, store) = temp_store();
    let lines = [
        talk("one"),
        json!({"events": [{"text": "hm"}, {"wait_for_file": gate.path()}]}),
        summary(),
        json!({"expect": {"messages": 3, "last_user_text": "so?"}, "events": [{"text": "a dot"}]}),
    ];
    let model = leak(scripted::model(&script(&lines)).unwrap());
    let mut h = Harness::new(in_store(model, &store));
    h.send("start").unwrap();
    let id = thread_of(&h.turn_envelopes());
    // Cancelled before there was an answer
    let mut send = TurnSend::text("what is this?");
    send.images.push(ImageIn {
        mime: "image/png".into(),
        data: png(),
        width: 1,
        height: 1,
    });
    h.client.blocking(Command::TurnSend(send)).unwrap();
    h.until(|event| matches!(event, Event::TextDelta { .. }));
    h.client.blocking(Command::TurnCancel).unwrap();
    h.turn();
    h.client.blocking(compact()).unwrap();
    h.turn();
    let history = h.client.history();
    assert_eq!(history.len(), 2);
    assert_eq!(text_at(&history, 1), "what is this?");
    assert!(matches!(&history[1], Message::User(content) if has_image(content)));
    // Its words are in the message itself, not in the checkpoint as well
    assert!(!text_at(&history, 0).contains("what is this?"));
    h.close();
    let mut h = reopen(model, &store, id);
    same(&h.client.history(), &history);
    h.send("so?").unwrap();
    let events = h.until(|event| matches!(event, Event::TurnEnded { turn: 4, .. }));
    assert_eq!(ended(&events), (Outcome::Completed, None));
}

#[test]
fn too_little_or_a_running_reply_is_refused() {
    let gate = Gate::new();
    let (mut h, model) = Harness::scripted(&script(&[
        json!({"events": [{"text": "short"}, {"wait_for_file": gate.path()}]}),
        talk("long"),
        summary(),
    ]));
    let refused = |h: &Harness| h.client.blocking(compact()).unwrap_err();
    let nothing = "Nothing to compact yet";
    assert_eq!(refused(&h).message, nothing);
    h.send("hi").unwrap();
    h.until(|event| matches!(event, Event::TextDelta { .. }));
    assert_eq!(refused(&h).code, ErrorCode::Busy);
    gate.open();
    h.turn();
    assert_eq!(refused(&h).code, ErrorCode::NothingToCompact);
    h.send("more").unwrap();
    h.turn();
    h.client.blocking(compact()).unwrap();
    h.turn();
    // Nothing new since
    assert_eq!(refused(&h).message, nothing);
    assert_eq!(scripted::consumed(model), 3);
}

#[test]
fn cancelling_or_a_failure_changes_nothing() {
    let gate = Gate::new();
    let (mut h, _) = Harness::scripted(&script(&[
        talk("one"),
        json!({"events": [{"usage": {"input": 5}}, {"text": SUMMARY}, {"wait_for_file": gate.path()}]}),
        json!({"events": [], "error": {"status": 500, "message": "overloaded"}}),
        json!({"events": [{"text": SUMMARY}], "stop": "max_tokens"}),
        json!({"events": [{"text": "I'd rather go on."}]}),
        json!({"expect": {"last_user_contains": "was not a summary"},
               "events": [{"tool_call": {"id": "c", "name": "bash", "arguments": {"command": "touch ran"}}}]}),
        json!({"expect": {"messages": 3}, "events": [{"text": "still here"}]}),
    ]));
    h.send("start").unwrap();
    h.turn();
    let history = h.client.history();
    h.client.blocking(compact()).unwrap();
    h.until(|event| matches!(event, Event::Usage { .. }));
    // A message that waits comes back, as with every turn that is cancelled
    let steer = Command::TurnSteer(TurnSend::text("later"));
    h.client.blocking(steer).unwrap();
    h.client.blocking(Command::TurnCancel).unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Cancelled, None));
    let Ok(Response::Queue { messages }) = h.client.blocking(Command::QueueList) else {
        panic!("no list");
    };
    assert!(messages.len() == 1 && messages[0].held);
    for reason in [
        "test returned 500 Internal Server Error: overloaded",
        "the summary was cut off",
        "the model didn't write a summary",
    ] {
        h.client.blocking(compact()).unwrap();
        let events = h.turn();
        assert_eq!(ended(&events), (Outcome::Failed, Some(reason.into())));
        assert!(!names(&events).contains(&"compacted".to_string()));
        assert!(!names(&events).contains(&"tool_started".to_string()));
    }
    same(&h.client.history(), &history);
    h.send("and now?").unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
}

#[test]
fn a_message_sent_meanwhile_goes_out_right_after() {
    let gate = Gate::new();
    let (mut h, _) = Harness::scripted(&script(&[
        talk("one"),
        json!({"events": [{"usage": {"input": 5}}, {"wait_for_file": gate.path()}, {"text": SUMMARY}]}),
        json!({"expect": {"messages": 2, "last_user_text": "steer"}, "events": [{"text": "ok"}]}),
        json!({"expect": {"messages": 4, "last_user_text": "queued"}, "events": [{"text": "ok"}]}),
    ]));
    h.send("start").unwrap();
    h.turn();
    h.client.blocking(compact()).unwrap();
    h.until(|event| matches!(event, Event::Usage { .. }));
    let queued = Command::TurnQueue(TurnSend::text("queued"));
    h.client.blocking(queued).unwrap();
    let steer = Command::TurnSteer(TurnSend::text("steer"));
    h.client.blocking(steer).unwrap();
    gate.open();
    let last = |event: &Event| matches!(event, Event::TurnEnded { turn: 4, .. });
    let events = h.until(last);
    assert_eq!(ended(&events), (Outcome::Completed, None));
}

#[test]
fn a_client_that_attaches_sees_that_it_runs() {
    let gate = Gate::new();
    let (mut h, _) = Harness::scripted(&script(&[
        talk("one"),
        json!({"events": [{"usage": {"input": 5}}, {"wait_for_file": gate.path()}, {"text": SUMMARY}]}),
    ]));
    h.send("start").unwrap();
    h.turn();
    h.client.blocking(compact()).unwrap();
    h.until(|event| matches!(event, Event::Usage { .. }));
    let attach = Attach {
        resume_after: None,
        replay: true,
        approvals: true,
        queue: 1_000,
    };
    let engine = h.client.engine().clone();
    let attached = h.runtime.block_on(engine.attach(attach)).unwrap();
    let Event::Synced { turn: Some(turn) } = &attached.synced else {
        panic!("{:?}", attached.synced);
    };
    assert_eq!(turn.compacting.as_ref().unwrap().trigger, Trigger::Manual);
    assert_eq!(turn.request, None);
    gate.open();
    h.turn();
}

#[test]
fn background_tasks_are_named_and_their_end_is_told_afterwards() {
    let gate = Gate::new();
    let command = format!(
        "until [ -e {} ]; do sleep 0.05; done; echo over",
        gate.path().display()
    );
    let start = json!({"command": command, "background": true});
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"tool_call": {"id": "c", "name": "bash", "arguments": start}}]}),
        talk("started"),
        summary(),
        json!({"expect": {"messages": 2, "last_user_contains": "Background task 1 finished"},
               "events": [{"text": "good"}]}),
    ]));
    h.send("start it").unwrap();
    h.turn();
    h.client.blocking(compact()).unwrap();
    h.turn();
    let checkpoint = text_at(&h.client.history(), 0);
    assert!(
        checkpoint.contains("- Task 1 is running for"),
        "{checkpoint}"
    );
    gate.open();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
}

#[test]
fn a_task_that_ends_during_a_cancelled_compaction_is_still_told() {
    let (gate, never) = (Gate::new(), Gate::new());
    let command = format!(
        "until [ -e {} ]; do sleep 0.05; done",
        gate.path().display()
    );
    let start = json!({"command": command, "background": true});
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"tool_call": {"id": "c", "name": "bash", "arguments": start}}]}),
        talk("started"),
        json!({"events": [{"usage": {"input": 5}}, {"wait_for_file": never.path()}]}),
        json!({"expect": {"last_user_contains": "Background task 1 finished"}, "events": [{"text": "good"}]}),
    ]));
    h.send("start it").unwrap();
    h.turn();
    h.client.blocking(compact()).unwrap();
    h.until(|event| matches!(event, Event::Usage { .. }));
    gate.open();
    h.until(|event| matches!(event, Event::TaskEnded { .. }));
    h.client.blocking(Command::TurnCancel).unwrap();
    assert_eq!(ended(&h.turn()).0, Outcome::Cancelled);
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
}

#[test]
fn a_conversation_that_cannot_be_sent_as_it_is_goes_as_text() {
    let text = json!({"expect": {"messages": 1, "tools": [], "last_user_contains": "[Assistant]\none and so on"},
                      "events": [{"text": SUMMARY}]});
    // The provider says that it is too long
    let (mut h, _) = Harness::scripted(&script(&[
        talk("one"),
        json!({"events": [], "error": {"status": 400, "message": "prompt is too long: 9 tokens > 8 maximum"}}),
        text.clone(),
    ]));
    h.send("start").unwrap();
    h.turn();
    h.client.blocking(compact()).unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));

    // It says so for every size
    let too_long = json!({"events": [], "error": {"status": 413, "message": ""}});
    let mut lines = vec![talk("one")];
    lines.extend(std::iter::repeat_n(too_long, 4));
    let (mut h, model) = Harness::scripted(&script(&lines));
    h.send("start").unwrap();
    h.turn();
    h.client.blocking(compact()).unwrap();
    let error = "the conversation is too long to summarize".to_string();
    assert_eq!(ended(&h.turn()), (Outcome::Failed, Some(error)));
    assert_eq!(scripted::consumed(model), 5);

    // The model can't see what is in it
    let mut blind = scripted::model(&script(&[text])).unwrap();
    blind.vision = false;
    let mut h = Harness::new(config(leak(blind)));
    let image = UserContent::Image {
        mime: "image/png".into(),
        data: png(),
    };
    let answer = crate::llm::AssistantMessage {
        content: vec![crate::llm::AssistantContent::Text(long("one"))],
        stop: StopReason::EndTurn,
    };
    for message in [Message::User(vec![image]), Message::Assistant(answer)] {
        h.client.engine().test_send(TestOp::PushHistory(message));
    }
    h.client.blocking(compact()).unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
}

#[test]
fn a_summary_refused_for_old_thinking_is_asked_for_without_it() {
    let (mut h, model) = Harness::scripted(&script(&[
        talk("one"),
        json!({"events": [], "error": {"status": 400, "message": "`thinking` is bound to a different conversation"}}),
        json!({"expect": {"messages": 3, "tools": ["bash"]}, "events": [{"text": SUMMARY}]}),
    ]));
    h.send("start").unwrap();
    h.turn();
    h.client.blocking(compact()).unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
    assert_eq!(scripted::consumed(model), 3);
}

#[test]
fn a_crash_leaves_the_thread_as_it_was_or_compacted() {
    let (_dir, store) = temp_store();
    let gate = Gate::new();
    let model = leak(
        scripted::model(&script(&[
            talk("one"),
            json!({"events": [{"usage": {"input": 5}}, {"wait_for_file": gate.path()}]}),
            summary(),
        ]))
        .unwrap(),
    );
    let mut h = Harness::new(in_store(model, &store));
    h.send("start").unwrap();
    let id = thread_of(&h.turn_envelopes());
    let before = h.client.history();
    h.client.blocking(compact()).unwrap();
    h.until(|event| matches!(event, Event::Usage { .. }));
    h.crash();
    let mut h = reopen(model, &store, id);
    same(&h.client.history(), &before);
    h.turn();
    let events = h.turn();
    assert!(events.iter().any(|event| matches!(
        event,
        Event::TurnEnded {
            turn: 2,
            outcome: Outcome::Interrupted,
            ..
        }
    )));
    h.client.blocking(compact()).unwrap();
    h.turn();
    let after = h.client.history();
    h.close();

    // It stops right after the record, before the turn's end is written
    let path = store.home().journal_file(id);
    let journal = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = journal.lines().collect();
    assert!(
        lines[lines.len() - 1].contains("turn_ended")
            && lines[lines.len() - 2].contains("compaction")
    );
    std::fs::write(&path, lines[..lines.len() - 1].join("\n") + "\n").unwrap();
    let h = reopen(model, &store, id);
    same(&h.client.history(), &after);
    h.close();

    // Or in the middle of the record
    let cut = lines[..lines.len() - 2].join("\n") + "\n" + &lines[lines.len() - 2][..50];
    std::fs::write(&path, cut).unwrap();
    let h = reopen(model, &store, id);
    same(&h.client.history(), &before);
}
