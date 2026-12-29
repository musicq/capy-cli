//! Session tests: real turns against the scripted model (llm::scripted), the real agent loop and real tools.
//! Each test gets its own model and script, and nothing here reads or writes ~/.capy

use std::time::Duration;

use serde_json::json;

use super::*;
use crate::client::{Client, Update, embedded};
use crate::llm::{self, scripted};
use crate::proto::Hello;

mod access;
mod agents;
mod auto;
mod background;
mod changes;
mod commands;
mod compaction;
mod context;
mod diff;
mod pictures;
mod refusals;
mod retry;
mod undo;
mod undo_files;
mod undo_sandbox;
mod waiting;

/// A session on its own runtime, and helpers to wait for what it emits
struct Harness {
    runtime: tokio::runtime::Runtime,
    client: Client,
}

impl Harness {
    fn new(config: Config) -> Self {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let client = embedded(config, Hello::tui(), runtime.handle()).unwrap();
        Self { runtime, client }
    }

    /// A session on a scripted model, with the TUI's defaults otherwise
    fn scripted(script: &str) -> (Self, &'static Model) {
        Self::scripted_with(scripted::model(script).unwrap())
    }

    fn scripted_with(model: Model) -> (Self, &'static Model) {
        let model = leak(model);
        (Self::new(config(model)), model)
    }

    fn send(&self, text: &str) -> CommandResult {
        self.client
            .blocking(Command::TurnSend(TurnSend::text(text)))
    }

    /// The next event, failing the test if none comes
    fn next(&mut self) -> Event {
        let updates = &mut self.client.updates;
        self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(20), updates.recv())
                .await
                .expect("an event in time")
                .and_then(Update::envelope)
                .expect("the session is running")
                .event
        })
    }

    /// Events up to the first one that matches, included
    fn until(&mut self, done: impl Fn(&Event) -> bool) -> Vec<Event> {
        let mut events = Vec::new();
        loop {
            let event = self.next();
            let last = done(&event);
            events.push(event);
            if last {
                return events;
            }
        }
    }

    /// Events up to the end of the turn
    fn turn(&mut self) -> Vec<Event> {
        self.until(|event| matches!(event, Event::TurnEnded { .. }))
    }
}

fn leak(model: Model) -> &'static Model {
    Box::leak(Box::new(model))
}

fn config(model: &'static Model) -> Config {
    let mut config = Config::new(
        &llm::REGISTRY,
        SessionPrompt::capture().unwrap(),
        SkillCatalog::default(),
    );
    config.model = model;
    config.effort = None;
    config
}

/// The event names, for checking the order
/// Without `context`, which comes with every reply and result (tests/context.rs)
fn names(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter(|event| !matches!(event, Event::Context(_)))
        .map(|event| {
            serde_json::to_value(event).unwrap()["event"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect()
}

fn ended(events: &[Event]) -> (Outcome, Option<String>) {
    match events.last() {
        Some(Event::TurnEnded { outcome, error, .. }) => (*outcome, error.clone()),
        other => panic!("the turn didn't end: {other:?}"),
    }
}

/// The text of each tool result in a history
fn results(history: &[Message]) -> Vec<(String, String)> {
    history
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some((result.call_id.clone(), result.content.clone())),
            _ => None,
        })
        .collect()
}

fn script(lines: &[serde_json::Value]) -> String {
    lines
        .iter()
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A reply that calls bash with this command
fn bash_call(id: &str, command: &str) -> serde_json::Value {
    json!({"events": [{"tool_call": {"id": id, "name": "bash", "arguments": {"command": command}}}]})
}

/// A command that asks for approval but would do nothing if it ran: the directory doesn't exist
fn risky_command(dir: &tempfile::TempDir) -> String {
    format!("rm -rf {}", dir.path().join("nothing-here").display())
}

#[test]
fn a_turn_runs_tools_and_keeps_the_history() {
    let (mut h, model) = Harness::scripted(&script(&[
        json!({"expect": {"last_user_text": "what's here?"}, "events": [
            {"text": "Let me look."},
            {"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": "echo hi"}}},
            {"usage": {"input": 100, "output": 10}},
        ]}),
        json!({"expect": {"tool_results": ["c1"], "tool_result_contains": "hi"}, "events": [
            {"text": "It says hi."},
            {"usage": {"input": 200, "output": 5, "cache_read": 50}},
        ]}),
    ]));
    assert_eq!(h.send("what's here?"), Ok(Response::Turn { turn: 1 }));
    let events = h.turn();
    assert_eq!(
        names(&events),
        [
            "thread_started",
            "turn_started",
            "user_message",
            "request_started",
            "text_delta",
            "tool_call_started",
            "usage",
            "reply",
            "tool_started",
            "tool_result",
            "request_started",
            "text_delta",
            "usage",
            "reply",
            "turn_ended",
        ]
    );
    assert_eq!(
        events[2],
        Event::UserMessage {
            turn: 1,
            shown: "what's here?".into(),
            client_msg_id: None,
            waiting: None,
            commands: Vec::new(),
            tasks: Vec::new(),
            from_capy: false,
            note: false,
        }
    );
    let Event::Reply {
        text,
        stop,
        tool_calls,
    } = &events[7]
    else {
        panic!("{:?}", events[7]);
    };
    assert_eq!((text.as_str(), stop.as_str()), ("Let me look.", "tool_use"));
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0].name, "bash");
    // Display text comes filled in, so clients never call the tools
    assert!(tool_calls[0].title.contains("echo hi"), "{tool_calls:?}");
    let Event::ToolResult {
        call_id,
        is_error,
        summary,
        ..
    } = &events[10]
    else {
        panic!("{:?}", events[10]);
    };
    assert_eq!((call_id.as_str(), *is_error), ("c1", false));
    assert!(summary.is_some());
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(scripted::consumed(model), 2);

    let history = h.client.history();
    assert!(matches!(
        history.as_slice(),
        [
            Message::User(_),
            Message::Assistant(_),
            Message::ToolResult(_),
            Message::Assistant(_)
        ]
    ));
    // Usage totals per model, as a reattaching client would get them
    let (usage, web) = h.client.usage();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].model, model.name());
    assert_eq!(
        usage[0].usage,
        Usage {
            input: 300,
            output: 15,
            cache_read: 50,
            cache_write: 0
        }
    );
    assert_eq!(web, 0);
    // Every event survives the wire format unchanged
    for event in &events {
        let line = serde_json::to_string(event).unwrap();
        assert_eq!(
            &serde_json::from_str::<Event>(&line).unwrap(),
            event,
            "{line}"
        );
    }
}

#[test]
fn a_second_message_waits_for_the_turn() {
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"text": "slow"}, {"pause_ms": 60_000}]}),
    ]));
    h.send("one").unwrap();
    h.until(|event| matches!(event, Event::TextDelta { .. }));
    let busy = h.send("two").unwrap_err();
    assert_eq!(busy.code, ErrorCode::Busy);
    assert_eq!(busy.message, "Wait until this reply finishes");
    h.client.blocking(Command::TurnCancel).unwrap();
}

#[test]
fn cancel_mid_stream_stops_the_request() {
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"text": "Thinking about"}, {"pause_ms": 60_000}, {"text": " never"}]}),
        json!({"expect": {"messages": 2}, "events": [{"text": "again"}]}),
    ]));
    h.send("one").unwrap();
    h.until(|event| matches!(event, Event::TextDelta { .. }));
    assert_eq!(h.client.state(), State::Running);
    assert_eq!(
        h.client.blocking(Command::TurnCancel),
        Ok(Response::Empty {})
    );
    let events = h.client.drain();
    assert_eq!(ended(&events), (Outcome::Cancelled, None));
    assert_eq!(h.client.state(), State::Idle);
    // The half reply never reached the history
    assert_eq!(h.client.history().len(), 1);
    // Cancelling when idle does nothing
    assert_eq!(
        h.client.blocking(Command::TurnCancel),
        Ok(Response::Empty {})
    );
    assert!(h.client.drain().is_empty());
    // The next message goes out with the history so far: the first message and the new one
    h.send("two").unwrap();
    let events = h.turn();
    assert_eq!(ended(&events).0, Outcome::Completed, "{events:?}");
}

#[test]
fn thinking_is_told_once_per_request_and_to_a_client_that_attaches() {
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"thinking": "a"}, {"thinking": "b"}, {"text": "Looking."},
            {"tool_call": {"id": "c1", "name": "ls", "arguments": {}}}]}),
        json!({"events": [{"text": "no thinking "}, {"thinking": "c"}, {"pause_ms": 60_000}]}),
    ]));
    h.send("look").unwrap();
    let events = h.until(|event| matches!(event, Event::RequestStarted { request: 2, .. }));
    let thinking = |events: &[Event]| {
        let started = |event: &&Event| matches!(event, Event::ThinkingStarted);
        events.iter().filter(started).count()
    };
    assert_eq!(thinking(&events), 1, "{events:?}");
    let at = |name: &str| names(&events).iter().position(|n| n == name).unwrap();
    assert!(at("thinking_started") < at("text_delta"));
    let events = h.until(|event| matches!(event, Event::ThinkingStarted));
    assert_eq!(thinking(&events), 1);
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
    assert_eq!(turn.request, Some(2));
    assert!(turn.thinking);
    h.client.blocking(Command::TurnCancel).unwrap();
    assert_eq!(ended(&h.turn()).0, Outcome::Cancelled);
}

#[test]
fn cancel_gives_unfinished_calls_a_result() {
    let dir = tempfile::tempdir().unwrap();
    let (mut h, _) = Harness::scripted(&script(&[
        bash_call("r1", &risky_command(&dir)),
        json!({"expect": {"tool_results": ["r1"], "tool_result_contains": "Cancelled by the user"}}),
    ]));
    h.send("clean up").unwrap();
    let events = h.until(|event| matches!(event, Event::ApprovalRequested { .. }));
    let Some(Event::ApprovalRequested(ApprovalInfo { approval_id, .. })) = events.last() else {
        unreachable!()
    };
    let approval_id = *approval_id;
    assert_eq!(h.client.state(), State::Approval);
    h.client.blocking(Command::TurnCancel).unwrap();
    assert_eq!(ended(&h.client.drain()), (Outcome::Cancelled, None));
    assert_eq!(
        results(&h.client.history()),
        [("r1".to_string(), "Cancelled by the user".to_string())]
    );
    // The approval went with the turn
    let stale = h
        .client
        .blocking(Command::ApprovalAnswer {
            approval_id,
            allow: true,
            scope: None,
        })
        .unwrap_err();
    assert_eq!(stale.code, ErrorCode::Stale);
    // The history is valid for the next request: the script checks the result is there
    h.send("never mind").unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
}

#[test]
fn a_denied_call_ends_the_turn_and_an_allowed_one_runs() {
    let dir = tempfile::tempdir().unwrap();
    let command = risky_command(&dir);
    let (mut h, model) = Harness::scripted(&script(&[
        json!({"events": [
            {"tool_call": {"id": "r1", "name": "bash", "arguments": {"command": command}}},
            {"tool_call": {"id": "r2", "name": "bash", "arguments": {"command": "echo after"}}},
        ]}),
        bash_call("r3", &command),
        json!({"expect": {"tool_results": ["r3"]}, "events": [{"text": "done"}]}),
    ]));

    h.send("clean up").unwrap();
    let events = h.until(|event| matches!(event, Event::ApprovalRequested { .. }));
    let Some(Event::ApprovalRequested(ApprovalInfo {
        approval_id,
        call_id,
        title,
        reason,
        ..
    })) = events.last().cloned()
    else {
        unreachable!()
    };
    assert_eq!(call_id, "r1");
    assert_eq!(reason, "deletes files recursively");
    assert!(title.contains("rm -rf"), "{title}");
    // Only the pending approval's id counts
    let wrong = Command::ApprovalAnswer {
        approval_id: approval_id + 1,
        allow: true,
        scope: None,
    };
    assert_eq!(h.client.blocking(wrong).unwrap_err().code, ErrorCode::Stale);
    h.client
        .blocking(Command::ApprovalAnswer {
            approval_id,
            allow: false,
            scope: None,
        })
        .unwrap();
    let events = h.turn();
    assert_eq!(
        events[0],
        Event::ApprovalResolved {
            approval_id,
            call_id: "r1".into(),
            allowed: false,
            by: AnsweredBy::Client
        }
    );
    // A denial ends the turn: no second request
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(scripted::consumed(model), 1);
    assert_eq!(
        results(&h.client.history()),
        [
            ("r1".to_string(), "The user denied this action".to_string()),
            (
                "r2".to_string(),
                "Not run: the user denied an earlier action".to_string()
            ),
        ]
    );

    h.send("go ahead").unwrap();
    let events = h.until(|event| matches!(event, Event::ApprovalRequested { .. }));
    let Some(Event::ApprovalRequested(ApprovalInfo { approval_id, .. })) = events.last() else {
        unreachable!()
    };
    h.client
        .blocking(Command::ApprovalAnswer {
            approval_id: *approval_id,
            allow: true,
            scope: None,
        })
        .unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None), "{events:?}");
    assert!(events.iter().any(|event| matches!(event,
        Event::ToolResult { call_id, is_error: false, .. } if call_id == "r3")));
}

#[test]
fn deny_continue_tells_the_model_and_carries_on() {
    let dir = tempfile::tempdir().unwrap();
    let model = leak(
        scripted::model(&script(&[
            bash_call("r1", &risky_command(&dir)),
            json!({
                "expect": {"tool_results": ["r1"], "tool_result_contains": "Denied: capy is running non-interactively"},
                "events": [{"text": "I can't delete it here."}],
            }),
        ]))
        .unwrap(),
    );
    let mut config = config(model);
    config.approval = ApprovalPolicy::DenyContinue;
    let mut h = Harness::new(config);
    h.send("clean up").unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None), "{events:?}");
    let resolved = events
        .iter()
        .find(|event| matches!(event, Event::ApprovalResolved { .. }));
    assert!(matches!(
        resolved,
        Some(Event::ApprovalResolved {
            allowed: false,
            by: AnsweredBy::Policy,
            ..
        })
    ));
    let requests = events
        .iter()
        .filter(|event| matches!(event, Event::RequestStarted { .. }))
        .count();
    assert_eq!(requests, 2);
    let (_, denied) = &results(&h.client.history())[0];
    assert!(denied.contains("(deletes files recursively)"), "{denied}");
}

#[test]
fn deny_continue_gives_up_after_too_many_denials() {
    let dir = tempfile::tempdir().unwrap();
    let line = bash_call("r", &risky_command(&dir));
    let lines = vec![line; MAX_DENIALS as usize + 1];
    let model = leak(scripted::model(&script(&lines)).unwrap());
    let mut config = config(model);
    config.approval = ApprovalPolicy::DenyContinue;
    let mut h = Harness::new(config);
    h.send("clean up").unwrap();
    let events = h.turn();
    assert_eq!(
        ended(&events),
        (
            Outcome::Failed,
            Some("stopped after 8 denied actions (use --allow-risky to run them)".into())
        )
    );
    assert_eq!(scripted::consumed(model), MAX_DENIALS as usize);
}

#[test]
fn allow_runs_risky_calls_without_asking() {
    let dir = tempfile::tempdir().unwrap();
    let model = leak(
        scripted::model(&script(&[
            bash_call("r1", &risky_command(&dir)),
            json!({"expect": {"tool_results": ["r1"]}, "events": [{"text": "gone"}]}),
        ]))
        .unwrap(),
    );
    let mut config = config(model);
    config.approval = ApprovalPolicy::Allow;
    let mut h = Harness::new(config);
    h.send("clean up").unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None), "{events:?}");
    assert!(events.iter().any(|event| matches!(
        event,
        Event::ApprovalResolved {
            allowed: true,
            by: AnsweredBy::Policy,
            ..
        }
    )));
}

#[test]
fn max_requests_stops_before_the_next_request() {
    let model = leak(
        scripted::model(&script(&[
            bash_call("c1", "echo one"),
            json!({"events": [{"text": "never"}]}),
        ]))
        .unwrap(),
    );
    let mut config = config(model);
    config.max_requests = Some(1);
    let mut h = Harness::new(config);
    h.send("go").unwrap();
    let events = h.turn();
    assert_eq!(
        ended(&events),
        (
            Outcome::Failed,
            Some("stopped: reached --max-turns 1".into())
        )
    );
    let requests = events
        .iter()
        .filter(|event| matches!(event, Event::RequestStarted { .. }))
        .count();
    assert_eq!(requests, 1);
    // The completed call kept its result; nothing was left without one
    assert_eq!(results(&h.client.history()).len(), 1);
}

#[test]
fn a_failed_request_ends_the_turn_with_its_error() {
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"text": "par"}], "error": {"status": 529, "message": "overloaded"}}),
    ]));
    h.send("hi").unwrap();
    let (outcome, error) = ended(&h.turn());
    assert_eq!(outcome, Outcome::Failed);
    assert!(error.unwrap().contains("overloaded"));
    assert_eq!(h.client.state(), State::Idle);
}

#[test]
fn model_and_effort_switches_are_per_model_and_checked() {
    let mut h = Harness::new(Config::new(
        &llm::REGISTRY,
        SessionPrompt::capture().unwrap(),
        SkillCatalog::default(),
    ));
    assert_eq!(h.client.snapshot.model.id, "deepseek-flash");
    let set = |h: &Harness, model: &str, effort: Option<&str>| {
        h.client.blocking(Command::SetModel {
            model: model.into(),
            effort: effort.map(str::to_string),
            save: false,
        })
    };
    let Ok(Response::ModelSet(opus)) = set(&h, "anthropic/claude-opus-5-5", Some("max")) else {
        panic!("switch failed");
    };
    assert_eq!(opus.model.id, "claude-opus-5-5");
    assert_eq!(opus.model.effort.as_deref(), Some("max"));
    assert_eq!(
        opus.model.efforts,
        ["low", "medium", "high", "xhigh", "max"]
    );
    assert_eq!(opus.save_error, None);
    assert_eq!(
        h.next(),
        Event::ModelChanged {
            model: opus.model.clone()
        }
    );
    // Haiku keeps its own default; Opus remembers max
    let Ok(Response::ModelSet(haiku)) = set(&h, "anthropic/claude-haiku-5-5", None) else {
        panic!("switch failed");
    };
    assert_eq!(haiku.model.effort.as_deref(), Some("medium"));
    let Ok(Response::Models { models }) = h.client.blocking(Command::ModelsList) else {
        panic!("no models");
    };
    let row = models
        .iter()
        .find(|row| row.model.id == "claude-opus-5-5")
        .unwrap();
    assert_eq!(row.model.effort.as_deref(), Some("max"));
    // The shared registry keeps its default
    assert_eq!(
        llm::REGISTRY
            .find("anthropic/claude-opus-5-5")
            .unwrap()
            .effort,
        Some("high")
    );

    let bad = set(&h, "anthropic/claude-opus-5-5", Some("huge")).unwrap_err();
    assert_eq!(bad.code, ErrorCode::BadEffort);
    assert_eq!(
        bad.message,
        "Unknown effort. Choose low, medium, high, xhigh, max"
    );
    let unknown = set(&h, "nobody/nothing", None).unwrap_err();
    assert_eq!(unknown.code, ErrorCode::UnknownModel);
    // Refused while a turn runs
    let _agent = h.client.start_test_turn();
    let busy = set(&h, "deepseek/deepseek-flash", None).unwrap_err();
    assert_eq!(busy.code, ErrorCode::Busy);
}

#[test]
fn the_turn_uses_the_effort_chosen_for_its_model() {
    let mut model = scripted::model("{}").unwrap();
    model.efforts = &["low", "high"];
    model.effort = Some("low");
    let model = leak(model);
    let mut config = config(model);
    config.effort = Some("high");
    let mut h = Harness::new(config);
    assert_eq!(h.client.snapshot.model.effort.as_deref(), Some("high"));
    h.send("hi").unwrap();
    assert!(matches!(
        h.next(),
        Event::ThreadStarted { saved: false, .. }
    ));
    assert_eq!(
        h.next(),
        Event::TurnStarted {
            turn: 1,
            model: model.name(),
            effort: Some("high".into()),
            kind: None
        }
    );
}

#[test]
fn a_text_only_model_refuses_images() {
    let mut model = scripted::model("{}").unwrap();
    model.vision = false;
    let model = leak(model);
    let h = Harness::new(config(model));
    let image = ImageIn {
        mime: "image/png".into(),
        data: "AA".into(),
        width: 2,
        height: 2,
    };
    let send = TurnSend {
        images: vec![image],
        ..TurnSend::text("look")
    };
    let error = h.client.blocking(Command::TurnSend(send)).unwrap_err();
    assert_eq!(error.code, ErrorCode::NoVision);
    assert_eq!(
        error.message,
        format!(
            "{} can't see images; use /model to switch to a model with vision",
            model.id
        )
    );
    // An image already in the history counts too
    h.client
        .push_history(Message::User(vec![UserContent::Image {
            mime: "image/png".into(),
            data: "AA".into(),
        }]));
    assert_eq!(h.send("and now?").unwrap_err().code, ErrorCode::NoVision);
    assert_eq!(h.client.history().len(), 1);
}

#[test]
fn images_are_labelled_on_screen_and_sent_to_the_model() {
    let (mut h, _) = Harness::scripted("{}");
    let send = TurnSend {
        images: vec![ImageIn {
            mime: "image/png".into(),
            data: "AA".into(),
            width: 3,
            height: 4,
        }],
        ..TurnSend::text("what's this?")
    };
    h.client.blocking(Command::TurnSend(send)).unwrap();
    let events = h.turn();
    assert!(matches!(&events[2],
        Event::UserMessage { shown, .. } if shown == "what's this? [image 3×4]"));
    let history = h.client.history();
    let Message::User(content) = &history[0] else {
        panic!("{history:?}");
    };
    assert!(matches!(&content[1], UserContent::Image { mime, .. } if mime == "image/png"));
}

#[test]
fn a_skill_invocation_is_expanded_for_the_model_only() {
    let workspace = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let skill = workspace.path().join(".capy/skills/review");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: review\ndescription: Review code.\n---\n# Review\nRun `scripts/check.sh`.\n",
    )
    .unwrap();
    let prompt = SessionPrompt::capture_in(workspace.path().to_path_buf()).unwrap();
    let catalog = SkillCatalog::discover(
        prompt.workspace_root(),
        prompt.git_root(),
        Some(&crate::paths::Home::new(home.path().join(".capy"))),
        Some(home.path()),
        true,
    );
    let model = leak(
        scripted::model(&script(&[
            json!({"expect": {
                "last_user_contains": "Run `scripts/check.sh`.",
                "system_contains": "<name>review</name>",
            }}),
            json!({"expect": {"last_user_text": "/review as typed"}}),
        ]))
        .unwrap(),
    );
    let mut config = Config::new(&llm::REGISTRY, prompt, catalog);
    config.model = model;
    let mut h = Harness::new(config);
    assert_eq!(
        h.client.snapshot.skills,
        [SkillInfo {
            name: "review".into(),
            description: "Review code.".into()
        }]
    );
    // The metadata is in the system prompt, the body isn't
    let system = h.client.system_prompt();
    assert!(system.contains("<name>review</name>") && !system.contains("scripts/check.sh"));

    h.send("/review src/main.rs").unwrap();
    let events = h.turn();
    assert!(matches!(&events[2],
        Event::UserMessage { shown, .. } if shown == "/review src/main.rs"));
    assert_eq!(ended(&events), (Outcome::Completed, None), "{events:?}");
    let history = h.client.history();
    let Message::User(content) = &history[0] else {
        panic!("{history:?}");
    };
    let UserContent::Text(sent) = &content[0] else {
        panic!("{content:?}");
    };
    assert!(sent.ends_with("src/main.rs"), "{sent}");

    // capy -p sends its prompt as is
    let send = TurnSend {
        expand_skills: false,
        ..TurnSend::text("/review as typed")
    };
    h.client.blocking(Command::TurnSend(send)).unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));

    // A skill that can't be read is refused before anything is sent
    std::fs::remove_file(skill.join("SKILL.md")).unwrap();
    let error = h.send("/review again").unwrap_err();
    assert_eq!(error.code, ErrorCode::SkillFailed);
    assert!(
        error.message.starts_with("Couldn't load skill review:"),
        "{}",
        error.message
    );
    assert_eq!(h.client.history().len(), 4);
}

#[test]
fn usage_counts_per_model_and_web_requests() {
    let (mut h, model) = Harness::scripted("{}");
    let agent = h.client.start_test_turn();
    let delta = Usage {
        input: 10,
        output: 2,
        ..Usage::default()
    };
    for event in [
        AgentEvent::Stream(StreamEvent::Usage(delta)),
        AgentEvent::WebRequest,
        AgentEvent::Stream(StreamEvent::Usage(delta)),
        AgentEvent::Stream(StreamEvent::Usage(Usage::default())),
        AgentEvent::Done,
    ] {
        agent.send(event).unwrap();
    }
    let events = h.turn();
    let usage: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::Usage {
                usage,
                web_requests,
                ..
            } => Some((*usage, *web_requests)),
            _ => None,
        })
        .collect();
    // An empty delta isn't worth an event; a web call is one with no tokens
    assert_eq!(usage, [(delta, 0), (Usage::default(), 1), (delta, 0)]);
    let (rows, web) = h.client.usage();
    assert_eq!(web, 1);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, model.id);
    assert_eq!(rows[0].usage.input, 20);
    assert_eq!(rows[0].price, model.price);
}

#[test]
fn usage_reported_before_a_cancel_still_counts() {
    let (mut h, _) = Harness::scripted("{}");
    let agent = h.client.start_test_turn();
    h.next();
    agent.send(AgentEvent::RequestStart).unwrap();
    let delta = Usage {
        input: 7,
        ..Usage::default()
    };
    agent
        .send(AgentEvent::Stream(StreamEvent::Usage(delta)))
        .unwrap();
    // No wait in between: the cancel is handled after what the agent sent before it
    h.client.blocking(Command::TurnCancel).unwrap();
    let events = h.client.drain();
    assert_eq!(names(&events), ["request_started", "usage", "turn_ended"]);
    assert_eq!(h.client.usage().0[0].usage, delta);
}

#[test]
fn info_and_ping() {
    let h = Harness::new(Config::new(
        &llm::REGISTRY,
        SessionPrompt::capture().unwrap(),
        SkillCatalog::default(),
    ));
    let Ok(Response::Info { markdown }) = h.client.blocking(Command::InfoGet {
        topic: Topic::Config,
    }) else {
        panic!("no info");
    };
    assert!(markdown.contains("Startup model"), "{markdown}");
    assert_eq!(h.client.blocking(Command::Ping), Ok(Response::Empty {}));
}

#[test]
fn commands_and_events_have_the_protocol_shape() {
    let send = Command::TurnSend(TurnSend::text("hi"));
    assert_eq!(
        serde_json::to_value(&send).unwrap(),
        json!({"method": "turn.send", "params": {
            "client_msg_id": null, "text": "hi", "images": [], "expand_skills": true,
        }})
    );
    // Optional params can be left out, and unknown fields are ignored
    let parsed: Command = serde_json::from_value(
        json!({"method": "turn.send", "params": {"text": "hi", "later": 1}}),
    )
    .unwrap();
    assert_eq!(parsed, send);
    assert_eq!(
        serde_json::to_value(Command::TurnCancel).unwrap(),
        json!({"method": "turn.cancel"})
    );
    let parsed: Command = serde_json::from_value(json!({"method": "approval.answer",
        "params": {"approval_id": 3, "allow": true}}))
    .unwrap();
    assert_eq!(
        parsed,
        Command::ApprovalAnswer {
            approval_id: 3,
            allow: true,
            scope: None,
        }
    );
    assert_eq!(
        serde_json::to_value(Command::InfoGet { topic: Topic::Mcp }).unwrap(),
        json!({"method": "info.get", "params": {"topic": "mcp"}})
    );

    assert_eq!(
        serde_json::to_value(Event::TextDelta { text: "hi".into() }).unwrap(),
        json!({"event": "text_delta", "data": {"text": "hi"}})
    );
    let parsed: Event = serde_json::from_value(
        json!({"event": "turn_ended", "data": {"turn": 2, "outcome": "cancelled", "error": null, "new": 1}}),
    )
    .unwrap();
    assert_eq!(
        parsed,
        Event::TurnEnded {
            reason: None,
            turn: 2,
            outcome: Outcome::Cancelled,
            error: None,
            changes: None,
        }
    );
    assert!(parsed.is_durable());
    assert!(
        !Event::TextDelta {
            text: String::new()
        }
        .is_durable()
    );

    assert_eq!(
        serde_json::to_value(Response::Turn { turn: 1 }).unwrap(),
        json!({"turn": 1})
    );
    // Untagged: each of these has to be read as itself
    let task: TaskInfo = serde_json::from_value(json!({
        "id": 1, "command": "make", "call_id": "c1", "state": "stopped", "stopped_by": "user", "started_ms": 5,
    }))
    .unwrap();
    for response in [
        Response::Waiting { waiting: 1 },
        Response::Queue {
            messages: Vec::new(),
        },
        Response::Taken {
            text: "a".into(),
            images: Vec::new(),
        },
        Response::Tasks {
            tasks: vec![task.clone()],
        },
        Response::TaskOutput {
            task: task.clone(),
            output: "o".into(),
            steps: vec![Step::Text { text: "o".into() }],
        },
        Response::Task { task },
    ] {
        let wire = serde_json::to_value(&response).unwrap();
        assert_eq!(serde_json::from_value::<Response>(wire).unwrap(), response);
    }
    assert_eq!(
        serde_json::to_value(CommandError::busy()).unwrap(),
        json!({"code": "busy", "message": "Wait until this reply finishes"})
    );
    assert_eq!(
        serde_json::to_value(ApprovalPolicy::DenyContinue).unwrap(),
        json!("deny-continue")
    );
    let row = ModelRow {
        model: ModelInfo {
            provider: "anthropic".into(),
            id: "claude-opus-5-5".into(),
            effort: Some("high".into()),
            efforts: vec!["high".into()],
            vision: true,
        },
        key: KeyStatus::AntLogin,
    };
    assert_eq!(
        serde_json::to_value(&row).unwrap(),
        json!({"provider": "anthropic", "id": "claude-opus-5-5", "effort": "high",
               "efforts": ["high"], "vision": true, "key": "ant_login"})
    );
    for stop in [
        StopReason::EndTurn,
        StopReason::ToolUse,
        StopReason::MaxTokens,
        StopReason::Refusal,
        StopReason::Other("pause".into()),
    ] {
        assert_eq!(parse_stop(stop_name(&stop)), stop);
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Threads: journalling, resume, locks. Every store is on a temporary directory

use crate::paths::Home;
use crate::thread::{self as threads, ThreadStore};

fn temp_store() -> (tempfile::TempDir, ThreadStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = ThreadStore::new(Home::new(dir.path().join("capy")));
    (dir, store)
}

fn in_store(model: &'static Model, store: &ThreadStore) -> Config {
    let mut config = config(model);
    config.store = Some(store.clone());
    config
}

/// A session continuing thread `id`, its events replayed
fn reopen(model: &'static Model, store: &ThreadStore, id: ThreadId) -> Harness {
    let mut config = in_store(model, store);
    config.resume = Some(open(store, id).unwrap());
    Harness::new(config)
}

impl Harness {
    fn next_envelope(&mut self) -> Envelope {
        let updates = &mut self.client.updates;
        self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(20), updates.recv())
                .await
                .expect("an event in time")
                .and_then(Update::envelope)
                .expect("the session is running")
        })
    }

    /// Envelopes up to the end of the turn
    fn turn_envelopes(&mut self) -> Vec<Envelope> {
        let mut envelopes = Vec::new();
        loop {
            let envelope = self.next_envelope();
            let last = matches!(envelope.event, Event::TurnEnded { .. });
            envelopes.push(envelope);
            if last {
                return envelopes;
            }
        }
    }

    /// End the session as the TUI does when it quits
    fn close(self) {
        self.client.close_blocking();
    }

    /// End it as a crash would: the session is gone without closing anything
    fn crash(self) {
        let Harness { runtime, client } = self;
        drop(runtime);
        drop(client);
    }

    fn thread_id(&mut self) -> ThreadId {
        let id = self.client.snapshot.thread_id;
        id.unwrap_or_else(|| panic!("no thread in the snapshot"))
    }
}

/// The durable events of a list: what a journal replays
fn durable(envelopes: &[Envelope]) -> Vec<Envelope> {
    envelopes
        .iter()
        .filter(|e| e.seq.is_some())
        .cloned()
        .collect()
}

fn thread_of(envelopes: &[Envelope]) -> ThreadId {
    envelopes
        .iter()
        .find_map(|e| match e.event {
            Event::ThreadStarted { id, .. } => Some(id),
            _ => None,
        })
        .expect("a thread_started event")
}

/// What is in the journal, without the records for `/undo`: the end of a step comes when it comes
fn record_types(store: &ThreadStore, id: ThreadId) -> Vec<String> {
    let text = std::fs::read_to_string(store.home().journal_file(id)).unwrap();
    text.lines()
        .map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).unwrap();
            value["type"].as_str().unwrap().to_string()
        })
        .filter(|name| name != "file_step")
        .collect()
}

fn tool_turn() -> String {
    script(&[
        json!({"events": [
            {"text": "Let me look."},
            {"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": "echo hi"}}},
            {"usage": {"input": 100, "output": 10}},
        ]}),
        json!({"expect": {"tool_results": ["c1"]}, "events": [
            {"text": "It says hi."},
            {"usage": {"input": 200, "output": 5, "cache_read": 50}},
        ]}),
        // The second turn, after the thread is reopened: the whole history is sent again
        json!({"expect": {"last_user_text": "and now?", "messages": 5}, "events": [{"text": "Still hi."}]}),
    ])
}

#[test]
fn durable_events_are_journalled_first_and_carry_their_seq() {
    let (_dir, store) = temp_store();
    let model = leak(scripted::model(&tool_turn()).unwrap());
    let mut h = Harness::new(in_store(model, &store));
    assert_eq!(h.client.snapshot.thread_id, None);
    h.send("what's here?").unwrap();
    let envelopes = h.turn_envelopes();
    let id = thread_of(&envelopes);
    // Durable events and only those have a seq, counting up from thread_started's 0. What only the journal has is
    // counted too
    for envelope in &envelopes {
        assert_eq!(
            envelope.seq.is_some(),
            envelope.event.is_durable(),
            "{envelope:?}"
        );
    }
    let seqs: Vec<u64> = envelopes.iter().filter_map(|e| e.seq).collect();
    assert!(seqs.is_sorted_by(|a, b| a < b), "{seqs:?}");
    assert!(matches!(
        envelopes[0],
        Envelope {
            seq: Some(0),
            event: Event::ThreadStarted { saved: true, .. }
        }
    ));
    assert_eq!(
        record_types(&store, id),
        [
            "thread_started",
            "turn_started",
            "user_message",
            "usage",
            "assistant_message",
            "tool_result",
            "usage",
            "assistant_message",
            "turn_ended",
        ]
    );
    // The session holds the thread's lock until it ends
    assert!(store.is_live(id));
    let meta = &store.list().unwrap()[0].meta;
    assert_eq!(meta.title, "what's here?");
    assert_eq!(meta.model.as_deref(), Some(model.name().as_str()));
    h.close();
    assert!(!store.is_live(id));
}

#[test]
fn a_session_nobody_typed_into_leaves_nothing_behind() {
    let (_dir, store) = temp_store();
    let mut model = scripted::model("{}").unwrap();
    model.efforts = &["low", "high"];
    model.effort = Some("low");
    let model = leak(model);
    let mut h = Harness::new(in_store(model, &store));
    // A switch before the first message has no thread to go to: its event has no seq
    h.client
        .blocking(Command::SetModel {
            model: model.name(),
            effort: Some("high".into()),
            save: false,
        })
        .unwrap();
    let events = h.client.drain_envelopes();
    assert!(
        matches!(
            events.as_slice(),
            [Envelope {
                seq: None,
                event: Event::ModelChanged { .. }
            }]
        ),
        "{events:?}"
    );
    h.close();
    assert!(!store.home().root().exists());
}

#[test]
fn a_reopened_thread_replays_what_was_shown_live() {
    let (_dir, store) = temp_store();
    let model = leak(scripted::model(&tool_turn()).unwrap());
    let mut h = Harness::new(in_store(model, &store));
    h.send("what's here?").unwrap();
    let live = h.turn_envelopes();
    let id = thread_of(&live);
    let history = h.client.history();
    let system = h.client.system_prompt();
    let usage = h.client.usage();
    let model_info = h.client.snapshot.model.clone();
    h.close();

    let mut h = reopen(model, &store, id);
    assert_eq!(h.client.drain_envelopes(), durable(&live));
    let snapshot = h.client.snapshot.clone();
    assert_eq!(snapshot.thread_id, Some(id));
    assert!(snapshot.last_seq >= live.last().unwrap().seq);
    assert_eq!((snapshot.usage.clone(), snapshot.web_requests), usage);
    assert_eq!(snapshot.model, model_info);
    assert!(snapshot.warnings.is_empty(), "{:?}", snapshot.warnings);
    assert_eq!(format!("{:?}", h.client.history()), format!("{history:?}"));
    // Byte-identical, so the provider's prompt cache still applies
    assert_eq!(h.client.system_prompt(), system);

    // The thread goes on where it was: turn 2, the next seq, the whole history sent (the script checks it)
    assert_eq!(h.send("and now?"), Ok(Response::Turn { turn: 2 }));
    let next = h.turn_envelopes();
    assert_eq!(
        ended(&next.iter().map(|e| e.event.clone()).collect::<Vec<_>>()).0,
        Outcome::Completed
    );
    assert_eq!(
        next.iter().find_map(|e| e.seq),
        Some(snapshot.last_seq.unwrap() + 1)
    );
}

#[test]
fn cancelled_results_are_journalled_but_never_replayed() {
    let (dir, store) = temp_store();
    let model = leak(
        scripted::model(&script(&[
            bash_call("r1", &risky_command(&dir)),
            json!({"expect": {"tool_results": ["r1"], "tool_result_contains": "Cancelled by the user"}}),
        ]))
        .unwrap(),
    );
    let mut h = Harness::new(in_store(model, &store));
    h.send("clean up").unwrap();
    let mut live = Vec::new();
    loop {
        let envelope = h.next_envelope();
        let asked = matches!(envelope.event, Event::ApprovalRequested { .. });
        live.push(envelope);
        if asked {
            break;
        }
    }
    h.client.blocking(Command::TurnCancel).unwrap();
    live.extend(h.client.drain_envelopes());
    // Live: no tool_result for the cancelled call; the turn_ended says it
    assert!(
        !live
            .iter()
            .any(|e| matches!(e.event, Event::ToolResult { .. }))
    );
    let id = thread_of(&live);
    h.close();
    let journal = std::fs::read_to_string(store.home().journal_file(id)).unwrap();
    assert!(journal.contains(r#""synthetic":"cancelled""#), "{journal}");

    let mut h = reopen(model, &store, id);
    assert_eq!(h.client.drain_envelopes(), durable(&live));
    assert_eq!(
        results(&h.client.history()),
        [("r1".to_string(), "Cancelled by the user".to_string())]
    );
    // The history is valid for the next request
    h.send("never mind").unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
}

#[test]
fn an_interrupted_turn_is_repaired_when_the_thread_is_opened() {
    let (_dir, store) = temp_store();
    let model = leak(
        scripted::model(&script(&[json!({
            "expect": {"tool_results": ["c1"], "tool_result_contains": "Interrupted: capy stopped"},
            "events": [{"text": "Let's check first."}],
        })]))
        .unwrap(),
    );
    // The first process runs a tool call by hand and dies while it runs
    let mut config = in_store(model, &store);
    let (manual, runs) = std::sync::mpsc::channel();
    config.manual = Some(manual);
    let mut h = Harness::new(config);
    h.send("deploy").unwrap();
    let agent = runs.try_recv().unwrap().events;
    agent.send(AgentEvent::RequestStart).unwrap();
    let call = ToolCall {
        id: "c1".into(),
        name: "bash".into(),
        arguments: json!({"command": "./deploy.sh"}),
    };
    agent
        .send(AgentEvent::Reply(llm::AssistantMessage {
            content: vec![llm::AssistantContent::ToolCall(call)],
            stop: StopReason::ToolUse,
        }))
        .unwrap();
    h.client.sync();
    let id = h.thread_id_from_events();
    h.crash();
    assert!(!store.is_live(id));

    let mut h = reopen(model, &store, id);
    let replay: Vec<Event> = h.client.drain();
    let n = replay.len();
    assert!(
        matches!(&replay[n - 2], Event::ToolResult { call_id, is_error: true, summary: Some(summary), .. }
            if call_id == "c1" && summary.starts_with("✗ Interrupted")),
        "{replay:?}"
    );
    assert_eq!(
        replay[n - 1],
        Event::TurnEnded {
            reason: None,
            turn: 1,
            outcome: Outcome::Interrupted,
            error: None,
            changes: None,
        }
    );
    assert_eq!(results(&h.client.history()).len(), 1);
    // Nothing is re-run; the next message goes out with a valid history
    assert_eq!(h.send("what happened?"), Ok(Response::Turn { turn: 2 }));
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
}

impl Harness {
    /// The thread id from the events so far (they are left out of later reads)
    fn thread_id_from_events(&mut self) -> ThreadId {
        thread_of(&self.client.drain_envelopes())
    }
}

#[test]
fn two_sessions_cannot_hold_one_thread() {
    let (_dir, store) = temp_store();
    let model = leak(scripted::model("{}\n{}").unwrap());
    let mut a = Harness::new(in_store(model, &store));
    a.send("hi").unwrap();
    let id = thread_of(&a.turn_envelopes());
    let refused = open(&store, id).err().expect("refused");
    assert!(matches!(refused, threads::Error::Locked(locked) if locked == id));
    assert_eq!(
        refused.to_string(),
        format!("thread {} is in use by another capy process", id.short())
    );
    a.close();
    // Released: another session can take it, and then it is that one's
    let mut b = reopen(model, &store, id);
    assert_eq!(b.thread_id(), id);
    assert!(matches!(open(&store, id), Err(threads::Error::Locked(_))));
    b.send("again").unwrap();
    assert_eq!(ended(&b.turn()), (Outcome::Completed, None));
}

#[test]
fn pruning_skips_the_thread_a_session_holds() {
    let (_dir, store) = temp_store();
    let model = leak(scripted::model("{}\n{}").unwrap());
    let mut old = Harness::new(in_store(model, &store));
    old.send("old").unwrap();
    let old_id = thread_of(&old.turn_envelopes());
    old.close();
    let mut live = Harness::new(in_store(model, &store));
    live.send("live").unwrap();
    let live_id = thread_of(&live.turn_envelopes());
    let later = std::time::SystemTime::now() + Duration::from_secs(3 * 24 * 3600);
    let report = store.prune(1, later).unwrap();
    assert_eq!(report.removed, [old_id]);
    assert_eq!(report.skipped_live, [live_id]);
    assert!(store.exists(live_id) && !store.exists(old_id));
}

#[test]
fn persist_false_writes_nothing() {
    let (_dir, store) = temp_store();
    let store = store.with_persist(false);
    let model = leak(scripted::model(&tool_turn()).unwrap());
    let mut h = Harness::new(in_store(model, &store));
    h.send("what's here?").unwrap();
    let envelopes = h.turn_envelopes();
    // Records still get their seq, but the thread says it isn't saved, and nothing is on disk
    assert!(matches!(
        envelopes[0].event,
        Event::ThreadStarted { saved: false, .. }
    ));
    assert!(
        envelopes
            .iter()
            .filter(|e| e.event.is_durable())
            .all(|e| e.seq.is_some())
    );
    assert!(h.client.drain().is_empty());
    h.close();
    assert!(!store.home().root().exists());
}

#[test]
fn continue_picks_the_newest_thread_of_the_project() {
    let (dir, store) = temp_store();
    let model = leak(scripted::model("{}\n{}\n{}").unwrap());
    let project = |name: &str| {
        let path = dir.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        SessionPrompt::capture_in(path).unwrap()
    };
    let (one, two) = (project("one"), project("two"));
    let thread_in = |prompt: &SessionPrompt| {
        let mut config = in_store(model, &store);
        config.prompt = prompt.clone();
        let mut h = Harness::new(config);
        h.send("hi").unwrap();
        let id = thread_of(&h.turn_envelopes());
        h.close();
        std::thread::sleep(Duration::from_millis(5));
        id
    };
    let first = thread_in(&one);
    let second = thread_in(&one);
    let other = thread_in(&two);
    assert_eq!(
        threads::pick(&store, &one.history_dir(), None).unwrap(),
        Some(second)
    );
    assert_eq!(
        threads::pick(&store, &two.history_dir(), None).unwrap(),
        Some(other)
    );
    let empty = dir.path().join("three");
    std::fs::create_dir_all(&empty).unwrap();
    assert_eq!(threads::pick(&store, &empty, None).unwrap(), None);
    // An id prefix names a thread from any project
    let prefix = first.short();
    assert_eq!(
        threads::pick(&store, &empty, Some(&prefix)).unwrap(),
        Some(first)
    );
}

#[test]
fn a_reopened_thread_keeps_its_model_and_effort_or_says_why_not() {
    let (_dir, store) = temp_store();
    let mut model = scripted::model("{}\n{}").unwrap();
    model.efforts = &["low", "high"];
    model.effort = Some("low");
    let model = leak(model);
    let mut h = Harness::new(in_store(model, &store));
    h.send("hi").unwrap();
    let id = thread_of(&h.turn_envelopes());
    h.client
        .blocking(Command::SetModel {
            model: model.name(),
            effort: Some("high".into()),
            save: false,
        })
        .unwrap();
    // Journalled, with the next seq
    assert!(matches!(
        h.client.drain_envelopes().as_slice(),
        [
            Envelope {
                seq: Some(_),
                event: Event::ModelChanged { .. }
            },
            Envelope {
                seq: None,
                event: Event::Context(_)
            }
        ]
    ));
    h.close();

    // Another default model: the thread's own wins, with the effort it was left at
    let other = leak(scripted::model("{}").unwrap());
    let mut config = in_store(other, &store);
    config.model = model;
    config.effort = None;
    config.resume = Some(open(&store, id).unwrap());
    let h = Harness::new(config);
    assert_eq!(h.client.snapshot.model.id, model.id);
    assert_eq!(h.client.snapshot.model.effort.as_deref(), Some("high"));
    h.close();

    // A model that is not configured any more: the default, and a warning
    let mut config = in_store(other, &store);
    config.resume = Some(open(&store, id).unwrap());
    let h = Harness::new(config);
    assert_eq!(h.client.snapshot.model.id, other.id);
    let warnings = h.client.snapshot.warnings.join("\n");
    assert!(warnings.contains("not configured any more"), "{warnings}");
    h.close();
}
