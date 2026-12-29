//! Compacting without being told to: when the window is nearly full, and when the provider says that it is too much

use super::waiting::Gate;
use super::*;
use crate::compact::Trigger;
use crate::llm::CompactionConfig;

const SUMMARY: &str = "## Goal\nCount to three";
const TOO_LONG: &str = "prompt is too long: 210000 tokens > 200000 maximum";

/// A reply that is long enough to be worth a compaction, after which `used` tokens of the window are taken
fn talk(used: u64) -> serde_json::Value {
    let text = "and so on ".repeat(3_000);
    json!({"events": [{"text": text}, {"usage": {"input": used - 100, "output": 100}}]})
}

fn tool(id: &str, used: u64) -> serde_json::Value {
    let command = "printf '%8000s' x";
    json!({"events": [
        {"text": "and so on ".repeat(3_000)},
        {"tool_call": {"id": id, "name": "bash", "arguments": {"command": command}}},
        {"usage": {"input": used - 100, "output": 100}}]})
}

fn summary() -> serde_json::Value {
    json!({"expect": {"last_user_contains": "## Facts to keep"},
           "events": [{"text": SUMMARY}, {"usage": {"input": 100, "cache_read": 10_000, "output": 50}}]})
}

fn refused() -> serde_json::Value {
    json!({"error": {"status": 400, "message": TOO_LONG}})
}

fn failed() -> serde_json::Value {
    json!({"error": {"status": 403, "message": "not allowed"}})
}

fn start(lines: &[serde_json::Value], window: Option<u64>, config_: CompactionConfig) -> Harness {
    let mut model = scripted::model(&script(lines)).unwrap();
    model.context_window = window;
    let mut config = config(leak(model));
    config.compaction = config_;
    Harness::new(config)
}

const ON: CompactionConfig = CompactionConfig {
    auto: true,
    at: None,
};
const OFF: CompactionConfig = CompactionConfig { auto: false, ..ON };
const WINDOW: Option<u64> = Some(100_000);

fn triggers(events: &[Event]) -> Vec<Trigger> {
    let compacted = events.iter().filter_map(|event| match event {
        Event::Compacted { trigger, .. } => Some(*trigger),
        _ => None,
    });
    compacted.collect()
}

fn notices(events: &[Event]) -> Vec<String> {
    let notices = events.iter().filter_map(|event| match event {
        Event::Notice {
            level: Level::Warn,
            show: Show::Message,
            text,
        } => Some(text.clone()),
        _ => None,
    });
    notices.collect()
}

fn reason(events: &[Event]) -> Option<EndReason> {
    match events.last() {
        Some(Event::TurnEnded { reason, .. }) => *reason,
        event => panic!("{event:?}"),
    }
}

/// `at` in the last thing said about the window
fn at(events: &[Event]) -> Option<u32> {
    let at = events.iter().rev().find_map(|event| match event {
        Event::Context(context) => Some(context.at),
        _ => None,
    });
    at.expect("a context event")
}

/// Send it, and expect the turn to work
fn say(h: &mut Harness, text: &str) -> Vec<Event> {
    h.send(text).unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None), "{text}");
    events
}

#[test]
fn a_nearly_full_window_is_compacted_before_the_next_message() {
    let next =
        json!({"expect": {"messages": 2, "last_user_text": "three"}, "events": [{"text": "ok"}]});
    let mut h = start(&[talk(79_000), talk(80_000), summary(), next], WINDOW, ON);
    assert!(triggers(&say(&mut h, "one")).is_empty());
    // 79% and a short message is still less
    let events = say(&mut h, "two");
    assert!(triggers(&events).is_empty());
    assert_eq!(at(&events), Some(80));
    let events = say(&mut h, "three");
    assert_eq!(triggers(&events), [Trigger::Auto]);
    let names = names(&events);
    let expected = [
        "turn_started",
        "user_message",
        "compaction_started",
        "usage",
        "compacted",
        "request_started",
    ];
    assert_eq!(names[..6], expected);
    assert_eq!(names[6..], ["text_delta", "reply", "turn_ended"]);
    // The first request of the turn, as far as its number goes
    assert!(events.contains(&Event::RequestStarted {
        turn: 3,
        request: 1
    }));
}

#[test]
fn it_happens_between_two_steps_and_the_work_goes_on() {
    let go = Gate::new();
    let done = Gate::new();
    let task = format!(
        "while [ ! -e {} ]; do sleep 0.01; done",
        done.path().display()
    );
    let next = json!({"expect": {"messages": 3, "last_user_text": "and be quick"},
                      "events": [{"text": "done"}]});
    let mut h = start(
        &[
            json!({"events": [
                {"tool_call": {"id": "c0", "name": "bash",
                    "arguments": {"command": task, "background": true}}},
                {"usage": {"input": 5_000, "output": 10}}]}),
            tool("c1", 85_000),
            json!({"events": [{"wait_for_file": go.path()}, {"text": SUMMARY}]}),
            next,
        ],
        WINDOW,
        ON,
    );
    h.send("one").unwrap();
    let mut events = h.until(|event| matches!(event, Event::CompactionStarted { .. }));
    // A steer and the end of a task, while it runs
    let steer = Command::TurnSteer(TurnSend::text("and be quick"));
    h.client.blocking(steer).unwrap();
    done.open();
    h.until(|event| matches!(event, Event::TaskEnded { .. }));
    go.open();
    events.extend(h.turn());
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(triggers(&events), [Trigger::Auto]);
    let history = h.client.history();
    let Message::User(checkpoint) = &history[0] else {
        panic!("{history:?}");
    };
    let UserContent::Text(checkpoint) = &checkpoint[0] else {
        panic!("{checkpoint:?}");
    };
    assert!(
        checkpoint.contains("in the middle of the work"),
        "{checkpoint}"
    );
    // The model hears of the task, then what the user said, both after the checkpoint
    let Message::User(news) = &history[1] else {
        panic!("{history:?}");
    };
    assert!(format!("{news:?}").contains("exit"), "{news:?}");
}

#[test]
fn it_can_be_off_or_at_another_size() {
    let mut h = start(&[talk(99_000), talk(99_000)], WINDOW, OFF);
    say(&mut h, "one");
    let events = say(&mut h, "two");
    assert!(triggers(&events).is_empty());
    assert_eq!(at(&events), None);
    let at = CompactionConfig { at: Some(40), ..ON };
    let mut h = start(&[talk(41_000), summary(), talk(10_000)], WINDOW, at);
    say(&mut h, "one");
    assert_eq!(triggers(&say(&mut h, "two")), [Trigger::Auto]);
    // Without a window there is nothing to go by
    let mut h = start(&[talk(990_000), talk(990_000)], None, ON);
    say(&mut h, "one");
    assert!(triggers(&say(&mut h, "two")).is_empty());
}

#[test]
fn a_large_window_is_not_filled_unless_the_file_says_so() {
    // 400,000 tokens are 57.1% of it
    let window = Some(700_000);
    // Large enough to be worth it: a tenth of the window
    let long = |tokens: u64| json!({"events": [{"text": "and so on ".repeat(20_000)}, {"usage": {"input": tokens, "output": 0}}]});
    let lines = [long(398_000), long(400_000), summary(), talk(10_000)];
    let mut h = start(&lines, window, ON);
    say(&mut h, "one");
    let events = say(&mut h, "two");
    assert!(triggers(&events).is_empty());
    // Not 58: it would never get there
    assert_eq!(at(&events), Some(57));
    assert_eq!(triggers(&say(&mut h, "three")), [Trigger::Auto]);

    let exact = CompactionConfig { at: Some(80), ..ON };
    let mut h = start(&[long(550_000), talk(550_000)], window, exact);
    say(&mut h, "one");
    let events = say(&mut h, "two");
    assert!(triggers(&events).is_empty());
    assert_eq!(at(&events), Some(80));
}

#[test]
fn it_stops_when_it_does_not_free_enough() {
    // The system prompt and the tools alone are more than half of 80% of this window, also without the web tools
    let window = Some(8_000);
    let long = |_| talk(7_500);
    let any = json!({"events": [{"text": SUMMARY}]});
    let mut h = start(
        &[long(0), any.clone(), long(1), long(2), any, long(3)],
        window,
        ON,
    );
    say(&mut h, "one");
    let events = say(&mut h, "two");
    assert_eq!(triggers(&events), [Trigger::Auto]);
    let notices = notices(&events);
    assert_eq!(notices.len(), 1);
    assert!(notices[0].starts_with("⚠ Compacting doesn't free enough"));
    assert_eq!(at(&events), None);
    // Not again and again
    let events = say(&mut h, "three");
    assert!(triggers(&events).is_empty() && self::notices(&events).is_empty());
    // The user can still do it, and it starts over
    h.client
        .blocking(Command::ThreadCompact { focus: None })
        .unwrap();
    let events = h.turn();
    assert_eq!(triggers(&events), [Trigger::Manual]);
    assert_eq!(at(&events), Some(80));
}

#[test]
fn a_failure_is_told_and_tried_again_later() {
    let mut h = start(
        &[
            talk(80_000),
            failed(),
            talk(84_000),
            talk(85_000),
            failed(),
            talk(90_000),
            failed(),
            talk(90_100),
            talk(94_000),
        ],
        WINDOW,
        ON,
    );
    say(&mut h, "one");
    let events = say(&mut h, "two");
    let first = notices(&events);
    assert_eq!(first.len(), 1);
    assert!(
        first[0].starts_with("⚠ Couldn't compact: test returned 403"),
        "{first:?}"
    );
    assert!(
        first[0].ends_with("not allowed. Going on without it."),
        "{first:?}"
    );
    assert_eq!(at(&events), Some(80));
    // 84% isn't 5 points more
    assert!(notices(&say(&mut h, "three")).is_empty());
    assert_eq!(notices(&say(&mut h, "four")).len(), 1);
    let events = say(&mut h, "five");
    let last = notices(&events);
    assert!(
        last[0].ends_with("capy won't try again by itself; /compact does."),
        "{last:?}"
    );
    assert_eq!(at(&events), None);
    assert!(notices(&say(&mut h, "six")).is_empty());
}

#[test]
fn a_failure_in_a_full_window_ends_the_turn() {
    let mut h = start(
        &[talk(96_000), failed(), summary(), talk(9_000)],
        WINDOW,
        ON,
    );
    say(&mut h, "one");
    h.send("two").unwrap();
    let events = h.turn();
    let (outcome, error) = ended(&events);
    assert_eq!(outcome, Outcome::Failed);
    let error = error.unwrap();
    assert!(
        error.starts_with("This conversation is too long for scripted-"),
        "{error}"
    );
    assert!(
        error.contains("compacting it failed: test returned 403"),
        "{error}"
    );
    assert!(
        error.ends_with("Use /compact to try again, or /new."),
        "{error}"
    );
    assert_eq!(reason(&events), Some(EndReason::ContextFull));
    // The message is still there
    h.client
        .blocking(Command::ThreadCompact { focus: None })
        .unwrap();
    assert_eq!(triggers(&h.turn()), [Trigger::Manual]);
    assert_eq!(h.client.history().len(), 2);
}

#[test]
fn a_request_that_is_too_long_is_compacted_and_made_again() {
    for window in [None, WINDOW] {
        let summary =
            json!({"expect": {"messages": 1, "tools": []}, "events": [{"text": SUMMARY}]});
        let again =
            json!({"expect": {"messages": 2, "last_user_text": "two"}, "events": [{"text": "ok"}]});
        let mut h = start(&[talk(50_000), refused(), summary, again], window, ON);
        say(&mut h, "one");
        let events = say(&mut h, "two");
        assert_eq!(triggers(&events), [Trigger::Overflow]);
        let requests: Vec<u32> = events
            .iter()
            .filter_map(|event| match event {
                Event::RequestStarted { request, .. } => Some(*request),
                _ => None,
            })
            .collect();
        assert_eq!(requests, [1, 1]);
        assert_eq!(reason(&events), None);
    }
}

#[test]
fn it_is_done_once_for_a_request() {
    let mut h = start(
        &[talk(50_000), refused(), summary_as_text(), refused()],
        None,
        ON,
    );
    say(&mut h, "one");
    h.send("two").unwrap();
    let events = h.turn();
    let (outcome, error) = ended(&events);
    let error = error.unwrap();
    assert_eq!(outcome, Outcome::Failed);
    assert!(
        error.starts_with("This conversation no longer fits scripted-")
            && error.contains("and compacting it didn't help. Use /model"),
        "{error}"
    );
    assert_eq!(reason(&events), Some(EndReason::ContextFull));

    // Refused as well, in every size
    let mut h = start(
        &[talk(50_000), refused(), refused(), refused(), refused()],
        None,
        ON,
    );
    say(&mut h, "one");
    h.send("two").unwrap();
    let events = h.turn();
    let error = ended(&events).1.unwrap();
    assert!(
        error.contains("failed: the conversation is too long to summarize. Use"),
        "{error}"
    );
    assert!(triggers(&events).is_empty());

    let mut h = start(&[talk(50_000), refused()], None, OFF);
    say(&mut h, "one");
    h.send("two").unwrap();
    let events = h.turn();
    let error = ended(&events).1.unwrap();
    assert!(
        error.ends_with("context window. Use /compact, or /new."),
        "{error}"
    );
    assert_eq!(reason(&events), Some(EndReason::ContextFull));
}

fn summary_as_text() -> serde_json::Value {
    json!({"expect": {"messages": 1}, "events": [{"text": SUMMARY}]})
}

#[test]
fn a_message_that_is_too_large_by_itself_does_not_block_the_thread() {
    let after =
        json!({"expect": {"messages": 2, "last_user_text": "sorry"}, "events": [{"text": "ok"}]});
    let mut h = start(&[refused(), refused(), summary_as_text(), after], None, ON);
    h.send(&"word ".repeat(100_000)).unwrap();
    let events = h.turn();
    let error = ended(&events).1.unwrap();
    assert!(
        error.starts_with("Your last message is too large for scripted-"),
        "{error}"
    );
    assert!(error.ends_with("Send a shorter one."), "{error}");
    assert!(triggers(&events).is_empty());
    // It is in the way until it is part of a summary
    let events = say(&mut h, "sorry");
    assert_eq!(triggers(&events), [Trigger::Overflow]);
}

#[test]
fn a_window_that_fills_up_during_a_reply_is_compacted() {
    let mut cut = tool("c1", 99_000);
    cut["stop"] = json!("model_context_window_exceeded");
    let after = json!({"expect": {"messages": 1, "last_user_contains": "in the middle of the work"},
                       "events": [{"text": "ok"}]});
    let mut h = start(&[cut.clone(), summary_as_text(), after], None, ON);
    let events = say(&mut h, "one");
    assert_eq!(triggers(&events), [Trigger::Overflow]);
    let result = events.iter().find_map(|event| match event {
        Event::ToolResult { is_error, .. } => Some(*is_error),
        _ => None,
    });
    assert_eq!(result, Some(true));

    // Again right after it: enough
    let mut h = start(&[cut.clone(), summary_as_text(), cut.clone()], None, ON);
    h.send("one").unwrap();
    let error = ended(&h.turn()).1.unwrap();
    assert!(error.contains("compacting it didn't help"), "{error}");

    let mut h = start(&[cut], None, OFF);
    h.send("one").unwrap();
    let error = ended(&h.turn()).1.unwrap();
    assert!(error.ends_with("Use /compact, or /new."), "{error}");
}

#[test]
fn after_a_text_that_was_cut_off_the_next_message_compacts() {
    let mut cut = talk(99_000);
    cut["stop"] = json!("model_context_window_exceeded");
    let after =
        json!({"expect": {"messages": 2, "last_user_text": "two"}, "events": [{"text": "ok"}]});
    let mut h = start(&[cut, summary_as_text(), after], None, ON);
    h.send("one").unwrap();
    let events = h.turn();
    assert_eq!(
        ended(&events).1.as_deref(),
        Some(crate::agent::CUT_OFF_FULL)
    );
    assert_eq!(reason(&events), Some(EndReason::ContextFull));
    assert_eq!(triggers(&say(&mut h, "two")), [Trigger::Overflow]);
}

#[test]
fn switching_to_a_smaller_window_compacts_first() {
    let (_dir, store) = temp_store();
    let mut small = scripted::model(&script(&[summary(), talk(9_000)])).unwrap();
    small.context_window = WINDOW;
    let small = leak(small);
    let mut large = scripted::model(&script(&[talk(300_000)])).unwrap();
    large.context_window = Some(1_000_000);
    let mut h = Harness::new(in_store(leak(large), &store));
    h.send("one").unwrap();
    let id = thread_of(&h.turn_envelopes());
    h.close();
    let mut config = in_store(small, &store);
    config.resume = Some(open(&store, id).unwrap());
    config.thread_model = false;
    let mut h = Harness::new(config);
    let context = h.client.snapshot.context.unwrap();
    assert_eq!((context.used, context.estimated), (300_000, true));
    h.turn();
    // 300,000 tokens don't fit into the new window either: as text
    h.send("two").unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(triggers(&events), [Trigger::Auto]);
}

#[test]
fn esc_stops_the_turn_and_replaces_nothing() {
    let never = Gate::new();
    let wait = json!({"events": [{"wait_for_file": never.path()}]});
    let mut h = start(&[talk(85_000), wait], WINDOW, ON);
    say(&mut h, "one");
    h.send("two").unwrap();
    h.until(|event| matches!(event, Event::CompactionStarted { .. }));
    h.client.blocking(Command::TurnCancel).unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Cancelled, None));
    assert_eq!(h.client.history().len(), 3);
}
