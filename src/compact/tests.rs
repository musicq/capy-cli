use serde_json::json;

use super::*;
use crate::llm::ToolResult;

fn said_by_user(text: &str) -> Arc<Message> {
    user(text.to_string())
}

fn reply(text: &str, calls: &[(&str, serde_json::Value)]) -> AssistantMessage {
    let mut content = vec![
        AssistantContent::Thinking {
            text: "secret thoughts".into(),
            signature: Some("sig".into()),
        },
        AssistantContent::Text(text.into()),
    ];
    content.extend(calls.iter().map(|(name, arguments)| {
        AssistantContent::ToolCall(ToolCall {
            id: format!("id-{name}"),
            name: name.to_string(),
            arguments: arguments.clone(),
        })
    }));
    AssistantMessage {
        content,
        stop: StopReason::EndTurn,
    }
}

fn answer(text: &str) -> Arc<Message> {
    Arc::new(Message::Assistant(reply(text, &[])))
}

fn result(content: String) -> Arc<Message> {
    Arc::new(Message::ToolResult(ToolResult {
        call_id: "id-bash".into(),
        content,
        is_error: false,
        images: Vec::new(),
    }))
}

fn calling(command: &str) -> Arc<Message> {
    Arc::new(Message::Assistant(reply(
        "",
        &[("bash", json!({"command": command}))],
    )))
}

fn image() -> UserContent {
    UserContent::Image {
        mime: "image/png".into(),
        data: "AAAA".into(),
    }
}

fn parts(messages: Vec<Arc<Message>>) -> Parts {
    Parts {
        summary: "## Goal\nShip it".into(),
        words: Vec::new(),
        messages,
        again: false,
        tasks: Vec::new(),
        open: Vec::new(),
        agents: Vec::new(),
        skills: Vec::new(),
        images: Vec::new(),
        running: false,
        window: Some(1_000_000),
    }
}

fn text(content: &[UserContent]) -> &str {
    match &content[0] {
        UserContent::Text(text) => text,
        UserContent::Image { .. } => panic!("the text comes first"),
    }
}

fn plan(messages: Vec<Arc<Message>>) -> Plan {
    Plan {
        refused: None,
        messages,
        again: false,
        focus: None,
        size: 0,
        system: 0,
        window: None,
        max_tokens: 32_000,
        wanted_tokens: 32_000,
        as_text: false,
        without_thinking: false,
    }
}

fn request_text(messages: &[Arc<Message>]) -> String {
    let Message::User(content) = &**messages.last().unwrap() else {
        panic!("the instructions come from the user's side");
    };
    text(content).to_string()
}

#[test]
fn a_checkpoint_has_its_parts_in_order() {
    let checkpoint = checkpoint(Parts {
        words: vec!["fix the login".into(), "and the logout".into()],
        tasks: vec![(3, "is running for 2m 5s".into(), "cargo watch".into())],
        skills: vec![("review".into(), "/s/review/SKILL.md".into())],
        images: vec![image()],
        running: true,
        ..parts(vec![
            said_by_user("fix the login"),
            calling("cargo test"),
            result("ok".into()),
        ])
    });
    assert_eq!(checkpoint.len(), 2);
    let text = text(&checkpoint);
    let places: Vec<usize> = [
        "from capy",
        "You are in the middle of the work",
        "# Summary\n\n## Goal\nShip it",
        "# What the user wrote",
        "<user_message>\nfix the login\n</user_message>\n<user_message>\nand the logout",
        "# The last part",
        "[User]\nfix the login\n\n[Tool call] bash {\"command\":\"cargo test\"}\n\n[Result]\nok",
        "- Task 3 is running for 2m 5s: cargo watch",
        "- review: /s/review/SKILL.md",
        "# Images",
    ]
    .iter()
    .map(|part| {
        text.find(part)
            .unwrap_or_else(|| panic!("{part} is not in {text}"))
    })
    .collect();
    assert!(places.is_sorted(), "{places:?}\n{text}");
    assert!(!text.contains("secret thoughts"));
}

#[test]
fn what_is_empty_has_no_heading() {
    let checkpoint = checkpoint(parts(vec![answer("hi")]));
    let text = text(&checkpoint);
    for heading in ["What the user wrote", "Background", "Skills", "Images"] {
        assert!(!text.contains(heading), "{text}");
    }
    assert!(!text.contains("in the middle"));
}

#[test]
fn every_part_is_limited() {
    let long = "word ".repeat(100_000);
    let huge = vec![
        said_by_user(&long),
        answer(&long),
        calling(&long),
        result(long.clone()),
        said_by_user(&long),
    ];
    for (window, most) in [
        (None, 30_000),
        (Some(1_000_000), 30_000),
        (Some(64_000), 11_000),
    ] {
        let made = checkpoint(Parts {
            words: vec![long.clone(), "short".into(), long.clone()],
            tasks: vec![(1, "is running".into(), long.clone())],
            images: (0..9).map(|_| image()).collect(),
            window,
            ..parts(huge.clone())
        });
        assert_eq!(made.len(), 1 + 5);
        let size = tokens(text(&made).len());
        assert!(size < most, "{size} for {window:?}");
    }
}

#[test]
fn the_users_newest_words_win() {
    let words: Vec<String> = (0..50)
        .map(|i| format!("message {i} {}", "x".repeat(200)))
        .collect();
    let kept = user_words(&words, 1_000);
    assert!(kept.starts_with("[4"), "{kept}");
    assert!(kept.contains("message 49 ") && kept.contains("message 48 "));
    assert!(!kept.contains("message 1 "));
    assert!(kept.find("message 48 ") < kept.find("message 49 "));
    // One that is too long is cut, not left out
    let kept = user_words(&["é".repeat(9_000)], 1_000);
    assert!(kept.contains("é… [cut]") && tokens(kept.len()) < 1_050);
}

#[test]
fn a_result_keeps_its_start_and_its_end() {
    let output = format!("start{}end", "é".repeat(5_000));
    let cut = head_and_tail(&output);
    assert!(cut.starts_with("starté") && cut.ends_with("éend"));
    assert!(cut.contains("[… 3008 characters left out …]"), "{cut}");
    let short = "é".repeat(2_000);
    assert_eq!(head_and_tail(&short), short);
}

#[test]
fn an_earlier_checkpoint_is_not_part_of_the_last_part() {
    let first = Arc::new(Message::User(checkpoint(parts(vec![answer("old news")]))));
    let second = checkpoint(Parts {
        again: true,
        ..parts(vec![first, said_by_user("next"), answer("new")])
    });
    let text = text(&second);
    assert!(!text.contains("old news"), "{text}");
    assert!(text.contains("[User]\nnext\n\n[Assistant]\nnew"));
}

#[test]
fn only_a_complete_summary_counts() {
    let ok = |text: &str| summary(&reply(text, &[]));
    assert_eq!(ok("## Goal\nx\n").unwrap(), "## Goal\nx");
    // What comes before the first heading isn't part of it, and the headings may look a bit different
    let text = "Here is the summary:\n\n**Goal:**\nx\n\n## next step\ny";
    assert_eq!(ok(text).unwrap(), "**Goal:**\nx\n\n## next step\ny");
    for text in ["", "Sure, I'll go on.", "Goal: win", "## Something else\nx"] {
        assert_eq!(ok(text), Err(NoSummary::SomethingElse), "{text}");
    }
    let calls = reply("## Goal\nx", &[("bash", json!({}))]);
    assert_eq!(summary(&calls), Err(NoSummary::SomethingElse));
    for (stop, why) in [
        (StopReason::MaxTokens, NoSummary::CutOff),
        (StopReason::ContextFull, NoSummary::NoRoom),
    ] {
        let mut cut = reply("## Goal\nx", &[]);
        cut.stop = stop;
        assert_eq!(summary(&cut), Err(why));
    }
}

#[test]
fn the_instructions_say_what_applies() {
    let mut plan = plan(vec![said_by_user("hi")]);
    let first = request_text(&request(&plan, false));
    assert!(first.contains("## Facts to keep") && first.contains("Don't call tools"));
    assert!(!first.contains("earlier summary") && !first.contains("special care"));
    plan.again = true;
    plan.focus = Some("the API decisions".into());
    let second = request(&plan, true);
    // The conversation itself is sent as it is
    assert!(Arc::ptr_eq(&second[0], &plan.messages[0]));
    let second = request_text(&second);
    for part in [
        "earlier summary",
        "special care of this: the API decisions",
        "was not a summary",
    ] {
        assert!(second.contains(part), "{part}");
    }
}

#[test]
fn as_text_the_oldest_get_shorter_first() {
    let mut messages = vec![said_by_user("CHECKPOINT")];
    for i in 0..10 {
        messages.push(calling(&format!("step-{i}")));
        messages.push(result(format!("output-{i} {}", "x".repeat(1_000))));
    }
    let mut plan = plan(messages);
    plan.again = true;
    let all = request_text(&text_request(&plan, false, None));
    assert!(all.contains("output-0") && all.contains("output-9"));
    assert!(!all.contains("secret thoughts"));

    let limit = tokens(all.len()) - 1_000;
    let some = request_text(&text_request(&plan, false, Some(limit)));
    assert!(tokens(some.len()) <= limit + 20);
    // The first results are gone, their calls aren't
    assert!(!some.contains("output-0") && some.contains("step-0") && some.contains("output-9"));

    let least = request_text(&text_request(&plan, false, Some(10)));
    assert!(
        least.contains("CHECKPOINT") && !least.contains("bash"),
        "{least}"
    );
    assert!(least.contains("[20 older messages left out]"));
}

#[test]
fn unanswered_messages_stay() {
    let history = vec![
        said_by_user("checkpoint"),
        answer("a"),
        said_by_user("b"),
        said_by_user("c"),
    ];
    assert_eq!(unanswered(&history, true), 2);
    assert_eq!(unanswered(&history[..2], true), 0);
    // A checkpoint isn't one of them, alone or not
    assert_eq!(unanswered(&history[..1], true), 0);
    assert_eq!(unanswered(&history[..1], false), 1);
    let after = apply(&history, vec![UserContent::Text("new".into())], 2);
    assert_eq!(after.len(), 3);
    assert!(Arc::ptr_eq(&after[1], &history[2]) && Arc::ptr_eq(&after[2], &history[3]));
}

#[test]
fn sizes_are_estimated_from_bytes() {
    assert_eq!(tokens(1_000), 400);
    assert_eq!(
        estimate_user(&[UserContent::Text("x".repeat(100)), image()]),
        3_040
    );
    // Thinking is sent back, so it counts
    assert!(estimate(&answer("")) > 0);
    assert_eq!(room(100_000, 60_000), 38_000);
    assert_eq!(room(100_000, 99_000), 0);
    assert_eq!(summary_tokens(Some("max"), Some(128_000)), 64_000);
    assert_eq!(summary_tokens(Some("high"), None), 32_000);
    assert_eq!(summary_tokens(None, Some(8_192)), 8_192);
}
