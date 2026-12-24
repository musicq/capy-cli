//! A provider that is busy or out of reach: the request is sent again (llm/retry.rs), and what works meanwhile

use super::waiting::Gate;
use super::*;
use crate::llm::RetryInfo;
use crate::session::WaitingMessage;

fn busy() -> serde_json::Value {
    json!({"error": {"status": 529, "message": "Overloaded"}})
}

/// The next try would be in five minutes: whatever a test does meanwhile, it does during the wait
fn long_wait() -> serde_json::Value {
    json!({"error": {"status": 429, "message": "Too fast", "retry_after": 300}})
}

fn says(text: &str) -> serde_json::Value {
    json!({"events": [{"text": text}]})
}

/// What clients were told, as (attempt, of), and (0, 0) for the end of it
fn retries(events: &[Event]) -> Vec<(u32, u32)> {
    let retries = events.iter().filter_map(|event| match event {
        Event::Retry { retry } => Some(retry.as_ref().map_or((0, 0), |r| (r.attempt, r.of))),
        _ => None,
    });
    retries.collect()
}

fn waits(event: &Event) -> bool {
    matches!(event, Event::Retry { retry: Some(_) })
}

fn reason(events: &[Event]) -> Option<EndReason> {
    match events.last() {
        Some(Event::TurnEnded { reason, .. }) => *reason,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_request_that_fails_twice_is_answered_in_the_end() {
    let (mut h, model) = Harness::scripted(&script(&[
        busy(),
        json!({"error": {"status": 500, "message": "oops"}}),
        json!({"expect": {"messages": 1}, "events": [{"text": "Here."}]}),
        // Each request has its own tries
        busy(),
        says("Again."),
    ]));
    h.send("go").unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(retries(&events), [(1, 10), (2, 10), (0, 0)]);
    let told = events.iter().find_map(|event| match event {
        Event::Retry { retry } => retry.clone(),
        _ => None,
    });
    assert_eq!(told.unwrap().reason, "test is overloaded");
    // It is one request, and the line about it is gone before its first text
    let numbers = events.iter().filter_map(|event| match event {
        Event::RequestStarted { request, .. } => Some(*request),
        _ => None,
    });
    assert_eq!(numbers.collect::<Vec<_>>(), [1, 1, 1]);
    let names = names(&events);
    let at = |name: &str| names.iter().rposition(|n| n == name).unwrap();
    assert!(at("retry") < at("text_delta"));
    assert_eq!(h.client.history().len(), 2);

    h.send("once more").unwrap();
    assert_eq!(retries(&h.turn()), [(1, 10), (0, 0)]);
    assert_eq!(scripted::consumed(model), 5);
}

#[test]
fn it_gives_up_and_the_message_stays() {
    let mut lines = vec![busy(); 11];
    lines.push(
        json!({"expect": {"messages": 2, "last_user_text": "continue"},
                      "events": [{"text": "Sorry for that."}]}),
    );
    let (mut h, model) = Harness::scripted(&script(&lines));
    h.send("go").unwrap();
    let events = h.turn();
    let error = "test is overloaded, and 10 more tries didn't help (529: Overloaded)";
    assert_eq!(ended(&events), (Outcome::Failed, Some(error.into())));
    assert_eq!(reason(&events), Some(EndReason::Unavailable));
    assert_eq!(retries(&events).len(), 10);
    assert_eq!(scripted::consumed(model), 11);
    h.send("continue").unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
}

#[test]
fn what_waiting_cannot_fix_fails_at_once() {
    for (line, says) in [
        (
            json!({"error": {"status": 401, "message": "invalid key"}}),
            "401 Unauthorized: invalid key",
        ),
        (
            json!({"error": {"status": 402, "message": "no credit"}}),
            "402 Payment Required",
        ),
        (
            json!({"error": {"status": 429, "message": "insufficient_quota"}}),
            "insufficient_quota",
        ),
        // The user has read a part of it
        (
            json!({"events": [{"text": "I th"}], "error": {"status": 529, "message": "busy"}}),
            "test returned 529 Overloaded: busy",
        ),
    ] {
        let (mut h, model) = Harness::scripted(&script(&[line, self::says("Not reached")]));
        h.send("go").unwrap();
        let events = h.turn();
        let (outcome, error) = ended(&events);
        assert_eq!(outcome, Outcome::Failed);
        assert!(error.as_ref().unwrap().contains(says), "{error:?}");
        assert_eq!((retries(&events), reason(&events)), (vec![], None));
        assert_eq!(scripted::consumed(model), 1);
    }
}

#[test]
fn a_server_that_wants_a_long_wait_is_not_waited_for() {
    let (mut h, _) = Harness::scripted(&script(&[json!({
        "error": {"status": 429, "message": "Daily limit", "retry_after": 7200}})]));
    h.send("go").unwrap();
    let events = h.turn();
    let error = "test's rate limit is reached, and it wants no other try for 120 minutes \
                 (429: Daily limit)";
    assert_eq!(ended(&events), (Outcome::Failed, Some(error.into())));
    assert_eq!(reason(&events), Some(EndReason::Unavailable));
}

#[test]
fn during_the_wait_clients_can_come_and_messages_and_esc_work() {
    let (mut h, model) = Harness::scripted(&script(&[
        long_wait(),
        json!({"expect": {"messages": 2}, "events": [{"text": "Fine."}]}),
    ]));
    h.send("go").unwrap();
    h.until(waits);
    assert_eq!(h.client.state(), State::Running);

    let session = h.client.session().unwrap().clone();
    let attached = h.runtime.block_on(session.attach(Attach {
        resume_after: None,
        replay: true,
        approvals: false,
        queue: 100,
    }));
    let Event::Synced { turn: Some(turn) } = attached.unwrap().synced.clone() else {
        panic!("no turn in progress");
    };
    assert_eq!(turn.request, None);
    let RetryInfo {
        reason,
        wait_ms,
        attempt,
        of,
    } = turn.retry.unwrap();
    assert_eq!(reason, "test's rate limit is reached");
    assert_eq!((attempt, of), (1, 10));
    assert!(wait_ms > 0 && wait_ms <= 300_000, "{wait_ms}");

    for command in [
        Command::TurnSteer(TurnSend::text("shorter")),
        Command::TurnQueue(TurnSend::text("then this")),
    ] {
        h.client.blocking(command).unwrap();
    }
    h.client.blocking(Command::TurnCancel).unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Cancelled, None));
    let Ok(Response::Queue { messages }) = h.client.blocking(Command::QueueList) else {
        panic!("no list");
    };
    let held = |message: &WaitingMessage| message.held;
    assert!(messages.len() == 2 && messages.iter().all(held));
    assert_eq!(scripted::consumed(model), 1);
    // The next one is a new start
    h.send("go on").unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(retries(&events), []);
}

#[test]
fn a_steer_goes_with_the_next_try() {
    let gate = Gate::new();
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"usage": {"input": 5}}, {"wait_for_file": gate.path()}],
               "error": {"status": 529, "message": "busy"}}),
        json!({"expect": {"messages": 2, "last_user_text": "shorter"}, "events": [{"text": "Ok."}]}),
    ]));
    h.send("go").unwrap();
    h.until(|event| matches!(event, Event::RequestStarted { .. }));
    let steer = Command::TurnSteer(TurnSend::text("shorter"));
    h.client.blocking(steer).unwrap();
    gate.open();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(retries(&events), [(1, 10), (0, 0)]);
}

#[test]
fn a_summary_is_asked_for_again_too() {
    let long = "and so on ".repeat(1_200);
    let mut lines = vec![
        json!({"events": [{"text": long}, {"usage": {"input": 9_000, "output": 1_000}}]}),
        busy(),
        busy(),
        json!({"expect": {"last_user_contains": "## Facts to keep"},
               "events": [{"text": "## Goal\nCount to three"}]}),
        json!({"events": [{"text": long}, {"usage": {"input": 9_000, "output": 1_000}}]}),
    ];
    lines.extend(vec![busy(); 11]);
    let (mut h, model) = Harness::scripted(&script(&lines));
    h.send("count").unwrap();
    h.turn();
    let compact = || Command::ThreadCompact { focus: None };
    h.client.blocking(compact()).unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(retries(&events), [(1, 10), (2, 10), (0, 0)]);
    assert!(names(&events).contains(&"compacted".to_string()));

    h.send("go on").unwrap();
    h.turn();
    let before = h.client.history().len();
    h.client.blocking(compact()).unwrap();
    let (outcome, error) = ended(&h.turn());
    assert_eq!(outcome, Outcome::Failed);
    let error = error.unwrap();
    assert!(error.starts_with("test is overloaded, and 10"), "{error}");
    assert_eq!(h.client.history().len(), before);
    assert_eq!(scripted::consumed(model), lines.len());
}
