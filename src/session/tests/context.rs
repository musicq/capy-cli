//! How full the context window is: what clients are told, and what a reply may take

use super::*;

/// The last thing said about the window
fn context(events: &[Event]) -> ContextInfo {
    let contexts = events.iter().rev().find_map(|event| match event {
        Event::Context(context) => Some(*context),
        _ => None,
    });
    contexts.unwrap_or_else(|| panic!("no context event: {events:?}"))
}

fn windowed(lines: &[serde_json::Value], window: Option<u64>) -> Model {
    let mut model = scripted::model(&script(lines)).unwrap();
    model.context_window = window;
    model
}

fn counted(used: u64) -> serde_json::Value {
    json!({"events": [{"text": "ok"},
        {"usage": {"input": used - 30, "cache_read": 10, "cache_write": 10, "output": 10}}]})
}

#[test]
fn it_is_what_the_provider_counted_and_a_little_for_what_came_after() {
    let command = "printf '%1000s' x";
    let (mut h, _) = Harness::scripted_with(windowed(
        &[
            json!({"events": [
                {"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": command}}},
                {"usage": {"input": 4_000, "output": 100}}]}),
            counted(5_000),
        ],
        Some(100_000),
    ));
    assert_eq!(h.client.snapshot.context, None);
    h.send("go").unwrap();
    let events = h.turn();
    let said: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Context(context) => Some((context.used, context.estimated)),
            _ => None,
        })
        .collect();
    assert_eq!(said.len(), 3, "{said:?}");
    assert_eq!(said[0], (4_100, false));
    assert!(
        (4_400..4_700).contains(&said[1].0) && !said[1].1,
        "{said:?}"
    );
    assert_eq!(said[2], (5_000, false));
    assert_eq!(context(&events).window, Some(100_000));
}

#[test]
fn a_reopened_thread_knows_it_until_the_model_changes() {
    let (_dir, store) = temp_store();
    let model = leak(windowed(&[counted(5_000), counted(6_000)], Some(100_000)));
    let mut h = Harness::new(in_store(model, &store));
    h.send("one").unwrap();
    let id = thread_of(&h.turn_envelopes());
    h.send("two").unwrap();
    h.turn();
    h.close();

    let known = ContextInfo {
        used: 6_000,
        estimated: false,
        window: Some(100_000),
        at: Some(80),
    };
    let mut h = reopen(model, &store, id);
    assert_eq!(h.client.snapshot.context, Some(known));
    // Another model counts differently, and has its own window
    let command = Command::SetModel {
        model: "anthropic/claude-opus-5-5".into(),
        effort: None,
        save: false,
    };
    h.client.blocking(command).unwrap();
    let info = loop {
        if let Event::Context(info) = h.next() {
            break info;
        }
    };
    let other = ContextInfo {
        estimated: true,
        window: Some(1_000_000),
        // 400,000 tokens
        at: Some(40),
        ..known
    };
    assert_eq!(info, other);
    h.close();
    // Also when the thread is opened with it
    let h = reopen(leak(windowed(&[], None)), &store, id);
    assert_eq!(h.client.snapshot.context, Some(other));
}

#[test]
fn after_a_compaction_and_in_older_threads_it_is_estimated() {
    let (dir, store) = temp_store();
    let long = "and so on ".repeat(1_200);
    let model = leak(windowed(
        &[
            json!({"events": [{"text": long}, {"usage": {"input": 50_000, "output": 10}}]}),
            json!({"events": [{"text": "## Goal\nx"}, {"usage": {"input": 50_000, "output": 10}}]}),
            counted(7_000),
        ],
        Some(100_000),
    ));
    let mut h = Harness::new(in_store(model, &store));
    h.send("one").unwrap();
    let id = thread_of(&h.turn_envelopes());
    h.client
        .blocking(Command::ThreadCompact { focus: None })
        .unwrap();
    let after = context(&h.turn());
    assert!(after.estimated && after.used < 20_000, "{after:?}");
    h.close();
    let mut h = reopen(model, &store, id);
    assert_eq!(h.client.snapshot.context, Some(after));
    h.send("two").unwrap();
    // The first two are the replay
    let turns = [h.turn(), h.turn(), h.turn()];
    let info = context(&turns[2]);
    assert_eq!((info.used, info.estimated), (7_000, false));
    h.close();

    // Without the numbers, as an older capy wrote it
    let path = crate::paths::Home::new(dir.path().join("capy")).journal_file(id);
    let journal = std::fs::read_to_string(&path).unwrap();
    assert!(journal.contains(r#""context_tokens":7000"#));
    let older = journal.replace(r#","context_tokens":7000"#, "");
    std::fs::write(&path, older).unwrap();
    let h = reopen(model, &store, id);
    assert!(h.client.snapshot.context.unwrap().estimated);
}

#[test]
fn a_request_asks_for_no_more_than_is_left() {
    let expect = |tokens: u32, used: u64| {
        let mut step = counted(used);
        step["expect"] = json!({"max_tokens": tokens});
        step
    };
    let mut model = windowed(
        &[
            // As much as the model can
            expect(64_000, 60_000),
            // 100,000 - 2% - 60,000 - the message
            expect(37_997, 97_000),
            // Never too little to say anything
            expect(8_000, 97_000),
        ],
        Some(100_000),
    );
    model.max_tokens = Some(64_000);
    let (mut h, _) = Harness::scripted_with(model);
    for text in ["one", "two two", "three"] {
        h.send(text).unwrap();
        assert_eq!(ended(&h.turn()), (Outcome::Completed, None), "{text}");
    }
}

#[test]
fn a_server_that_counts_nothing_leaves_an_estimate() {
    let (mut h, _) = Harness::scripted_with(windowed(&[json!({"events": [{"text": "ok"}]})], None));
    h.send("one").unwrap();
    let info = context(&h.turn());
    assert!(info.estimated && info.used > 1_000 && info.window.is_none());
}
