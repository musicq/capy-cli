//! Sub-agents: what the main agent is told, when, and what they may do. Each has its own lines in the script
//! (`"agent": title`), so nothing here depends on which of them is faster

use std::path::Path;

use super::background::{copy, open_gate, position, says, told};
use super::*;
use crate::llm::Registry;
use crate::session::handover::Freeze;
use crate::subagent::{Limit, Step};
use crate::tasks::{StoppedBy, TaskState};
use crate::thread::journal;

fn start(id: &str, title: &str) -> serde_json::Value {
    let arguments = json!({"title": title, "prompt": format!("Do this: {title}")});
    json!({"tool_call": {"id": id, "name": "agent", "arguments": arguments}})
}

fn start_with(id: &str, title: &str, model: &str) -> serde_json::Value {
    let arguments = json!({"title": title, "prompt": "Look", "model": model});
    json!({"tool_call": {"id": id, "name": "agent", "arguments": arguments}})
}

fn calls(calls: &[serde_json::Value]) -> serde_json::Value {
    json!({"events": calls})
}

/// Holds sub-agents back until the turn that started them is over: the next request would take along the report of a
/// faster one
struct Gate(tempfile::TempDir);

impl Gate {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn open(&self) {
        open_gate(&self.0.path().join("open"));
    }

    /// This line, behind the gate
    fn hold(&self, mut line: serde_json::Value) -> serde_json::Value {
        let wait = json!({"wait_for_file": self.0.path().join("open")});
        match line
            .get_mut("events")
            .and_then(|events| events.as_array_mut())
        {
            Some(events) => events.insert(0, wait),
            None => line["events"] = json!([wait]),
        }
        line
    }
}

/// A sub-agent's reply once this file exists
fn when(title: &str, gate: &Path, text: &str) -> serde_json::Value {
    json!({"agent": title, "events": [{"wait_for_file": gate}, {"text": text}]})
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> serde_json::Value {
    json!({"tool_call": {"id": id, "name": name, "arguments": arguments}})
}

impl Harness {
    fn limited(script: &[serde_json::Value], limits: Limits) -> Self {
        let model = leak(scripted::model(&self::script(script)).unwrap());
        let mut config = config(model);
        config.agent_limits = limits;
        Self::new(config)
    }

    fn output(&self, id: u64) -> (TaskInfo, String, Vec<Step>) {
        match self.client.blocking(Command::TaskOutput { id }) {
            Ok(Response::TaskOutput {
                task,
                output,
                steps,
            }) => (task, output, steps),
            other => panic!("{other:?}"),
        }
    }

    fn now(&self) -> Snapshot {
        self.client.snapshot_now()
    }

    /// The user messages the model got, as text
    fn heard(&self) -> Vec<String> {
        let text = |message: &Message| match message {
            Message::User(content) => match &content[0] {
                UserContent::Text(text) => Some(text.clone()),
                UserContent::Image { .. } => None,
            },
            _ => None,
        };
        self.client.history().iter().filter_map(text).collect()
    }
}

/// The one sub-agent's end, after its own turn
fn end_of(h: &mut Harness, id: u64) -> TaskInfo {
    let events = h.until(|event| matches!(event, Event::TaskEnded { task } if task.id == id));
    match events.last() {
        Some(Event::TaskEnded { task }) => task.clone(),
        _ => unreachable!(),
    }
}

#[test]
fn the_report_starts_a_turn_and_its_tokens_count() {
    let gate = Gate::new();
    let (mut h, model) = Harness::scripted(&script(&[
        json!({"expect": {"tools": ["agent", "task", "bash"]}, "events": [
            start("a1", "Find it"), {"usage": {"input": 1000, "output": 10}}]}),
        json!({"expect": {"tool_results": ["a1"], "tool_result_contains": "Started as agent 1. "},
               "events": [{"text": "It looks."}, {"usage": {"input": 1100, "output": 5}}]}),
        gate.hold(json!({"agent": "Find it",
               "expect": {"last_user_text": "Do this: Find it", "messages": 1, "tools": ["read_file", "grep"],
                          "system_contains": "You are a sub-agent of capy"},
               "events": [call("r1", "read_file", json!({"path": "Cargo.toml"})),
                          {"usage": {"input": 70_000, "output": 20}}]})),
        json!({"agent": "Find it", "expect": {"tool_results": ["r1"], "tool_result_contains": "capy"},
               "events": [{"text": "It's in Cargo.toml:1"}, {"usage": {"cache_read": 80_000, "output": 30}}]}),
        json!({"expect": {"last_user_contains": "Its report:\nIt's in Cargo.toml:1", "messages": 5},
               "events": [{"text": "Found."}, {"usage": {"input": 1200, "output": 5}}]}),
    ]));
    h.send("where is it?").unwrap();
    let mut events = h.turn();
    gate.open();
    events.extend(h.end_of_turn(2));
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(told(&events), [(2, vec![1])]);
    let names = names(&events);
    let at = |name: &str| names.iter().position(|n| n == name).unwrap();
    assert!(at("task_started") < at("tool_result"));
    // The clients see one task with all that is known of it
    let started = events.iter().find_map(|event| match event {
        Event::TaskStarted { task } => Some(task.clone()),
        _ => None,
    });
    let started = started.unwrap();
    assert_eq!(
        (started.command.as_str(), started.call_id.as_str()),
        ("Find it", "a1")
    );
    let info = started.agent.unwrap();
    assert_eq!((info.kind.as_str(), info.model), ("explore", model.name()));
    assert!(!info.other_model);
    let task = h.tasks().remove(0);
    let agent = task.agent.clone().unwrap();
    assert_eq!((task.state, task.exit_code), (TaskState::Finished, Some(0)));
    assert_eq!((agent.requests, agent.usage.total()), (2, 150_050));
    assert_eq!((agent.limit, agent.error, agent.doing), (None, None, None));
    // Counted in the thread's total, and apart. Not in what fills the context window
    let snapshot = h.now();
    assert_eq!(snapshot.usage.len(), 1);
    assert_eq!(snapshot.usage[0].usage.total(), 150_050 + 3320);
    assert_eq!(snapshot.agents_usage[0].usage.total(), 150_050);
    assert_eq!(snapshot.context.unwrap().used, 1205);
    // What it did
    let (_, output, steps) = h.output(1);
    let titles = |step: &Step| match step {
        Step::Prompt { text } => format!("prompt {text}"),
        Step::Text { text } => format!("text {text}"),
        Step::Call { title, result } => format!("call {title} {}", result.is_some()),
        other => format!("{other:?}"),
    };
    assert_eq!(
        steps.iter().map(titles).collect::<Vec<_>>(),
        [
            "prompt Do this: Find it",
            "call read_file  Cargo.toml true",
            "text It's in Cargo.toml:1"
        ]
    );
    assert!(output.starts_with("Do this: Find it\n\nread_file  Cargo.toml  · "));
    assert_eq!(scripted::consumed(model), 5);
}

#[test]
fn four_run_at_once_a_fifth_does_not_and_one_turn_has_all_reports() {
    let dir = tempfile::tempdir().unwrap();
    let gate = |i: usize| dir.path().join(i.to_string());
    let titles = ["one", "two", "three", "four", "five"];
    let all: Vec<_> = titles.iter().map(|title| start(title, title)).collect();
    let mut lines = vec![
        calls(&all),
        json!({"expect": {"tool_result_contains": "4 agents are running already, which is the most there can be: 1 \
                                                   (one), 2 (two), 3 (three), 4 (four). Nothing was started"},
               "events": [{"text": "They look."}]}),
        json!({"expect": {"last_user_contains": "Agent 4 finished after 0s.\nTitle: four\nIts report:\nreport four"},
               "events": [{"text": "All there."}]}),
    ];
    for (i, title) in titles.iter().take(4).enumerate() {
        lines.push(when(title, &gate(i), &format!("report {title}")));
    }
    let (mut h, model) = Harness::scripted(&script(&lines));
    h.send("go").unwrap();
    let events = h.turn();
    let errors = events
        .iter()
        .filter(|e| matches!(e, Event::ToolResult { is_error: true, .. }));
    assert_eq!(errors.count(), 1);
    assert_eq!(h.tasks().len(), 4);
    // The thread is free meanwhile
    assert_eq!(h.client.state(), State::Idle);
    for i in 0..3 {
        open_gate(&gate(i));
        end_of(&mut h, i as u64 + 1);
    }
    h.stays_idle();
    open_gate(&gate(3));
    let events = h.end_of_turn(2);
    assert_eq!(told(&events), [(2, vec![1, 2, 3, 4])]);
    let heard = h.heard();
    for title in &titles[..4] {
        assert!(heard[1].contains(&format!("Its report:\nreport {title}")));
    }
    assert_eq!(scripted::consumed(model), 7);
}

#[test]
fn a_report_waits_for_the_others_even_if_the_last_one_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let (fast, never) = (dir.path().join("fast"), dir.path().join("never"));
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[start("a", "fast"), start("b", "slow")]),
        says("They look."),
        when("fast", &fast, "Here."),
        when("slow", &never, "Never."),
        json!({"expect": {"last_user_contains": "Agent 2 was stopped by the user after "},
               "events": [{"text": "One is enough."}]}),
    ]));
    h.send("go").unwrap();
    h.turn();
    open_gate(&fast);
    end_of(&mut h, 1);
    h.stays_idle();
    h.client.blocking(Command::TaskStop { id: 2 }).unwrap();
    let events = h.end_of_turn(2);
    assert_eq!(told(&events), [(2, vec![1, 2])]);
    assert!(h.heard()[1].contains("It had written nothing yet."));
}

#[test]
fn a_message_takes_along_the_reports_that_are_there() {
    let dir = tempfile::tempdir().unwrap();
    let (fast, slow) = (dir.path().join("fast"), dir.path().join("slow"));
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[start("a", "fast"), start("b", "slow")]),
        says("They look."),
        when("fast", &fast, "Here."),
        when("slow", &slow, "There."),
        json!({"expect": {"last_user_text": "and?"}, "events": [{"text": "One said: here."}]}),
        json!({"expect": {"last_user_contains": "Its report:\nThere."}, "events": [{"text": "And there."}]}),
    ]));
    h.send("go").unwrap();
    h.turn();
    open_gate(&fast);
    end_of(&mut h, 1);
    h.send("and?").unwrap();
    let events = h.end_of_turn(2);
    assert_eq!(told(&events), [(2, vec![1])]);
    open_gate(&slow);
    let events = h.end_of_turn(3);
    assert_eq!(told(&events), [(3, vec![2])]);
}

#[test]
fn only_so_many_start_without_a_word_from_the_user() {
    // MAX_UNASKED is 6 in tests. Each round has its gate, and each agent its own lines
    let gates = [Gate::new(), Gate::new(), Gate::new()];
    let numbers = |numbers: std::ops::Range<usize>| -> Vec<serde_json::Value> {
        let start = |i| start(&format!("a{i}"), &format!("no {i}"));
        numbers.map(start).collect()
    };
    let mut lines = vec![
        calls(&numbers(0..4)),
        says("Waiting."),
        calls(&numbers(4..7)),
        json!({"expect": {"tool_result_contains": "6 agents were started since the user last wrote"},
               "events": [{"text": "Six were enough."}]}),
        says("Done."),
        calls(&numbers(7..8)),
        json!({"expect": {"tool_result_contains": "Started as agent 7"}, "events": [{"text": "One more."}]}),
        says("Done again."),
    ];
    for (number, gate) in [(0, 0), (1, 0), (2, 0), (3, 0), (4, 1), (5, 1), (7, 2)] {
        let line = json!({"agent": format!("no {number}"), "events": [{"text": "Yes."}]});
        lines.push(gates[gate].hold(line));
    }
    let (mut h, model) = Harness::scripted(&script(&lines));
    h.send("go").unwrap();
    h.turn();
    gates[0].open();
    h.end_of_turn(2);
    gates[1].open();
    h.end_of_turn(3);
    h.send("once more").unwrap();
    h.end_of_turn(4);
    gates[2].open();
    h.end_of_turn(5);
    assert_eq!(scripted::consumed(model), lines.len());
}

#[test]
fn a_busy_service_is_asked_again() {
    let gate = Gate::new();
    let first = |title: &str, status: u16| {
        gate.hold(json!({"agent": title, "error": {"status": status, "message": "slow down"}}))
    };
    let busy = |title: &str, status: u16| json!({"agent": title, "error": {"status": status, "message": "slow down"}});
    let mut lines = vec![
        calls(&[
            start("a", "once"),
            start("b", "always"),
            start("c", "refused"),
            start("d", "late"),
        ]),
        says("They look."),
        first("once", 429),
        json!({"agent": "once", "expect": {"messages": 1}, "events": [call("l", "ls", json!({}))]}),
        busy("once", 503),
        busy("once", 529),
        json!({"agent": "once", "expect": {"tool_results": ["l"]}, "events": [{"text": "Got through."}]}),
        first("always", 429),
        first("refused", 401),
        // Some of the reply was there already
        gate.hold(json!({"agent": "late", "events": [{"text": "I think"}], "error": {"status": 500, "message": "oops"}})),
        says("Seen."),
    ];
    lines.extend(vec![busy("always", 500); 10]);
    let (mut h, model) = Harness::scripted(&script(&lines));
    h.send("go").unwrap();
    h.turn();
    gate.open();
    h.end_of_turn(2);
    let tasks = h.tasks();
    let agent = |i: usize| tasks[i].agent.clone().unwrap();
    assert_eq!((agent(0).error, agent(0).requests), (None, 2));
    let error = "test had a server error (500), and 10 more tries didn't help (500: slow down)";
    assert_eq!(agent(1).error.as_deref(), Some(error));
    assert_eq!(tasks[1].exit_code, Some(1));
    assert!(agent(2).error.unwrap().contains("401"));
    assert!(agent(3).error.unwrap().contains("oops"));
    assert_eq!(scripted::consumed(model), lines.len());
    let heard = h.heard();
    assert!(heard[1].contains("Agent 2 failed after 0s: test had a server error"));
}

#[test]
fn an_empty_last_reply_is_asked_about_once() {
    let gate = Gate::new();
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[
            start("a", "second"),
            start("b", "never"),
            start("c", "refusal"),
        ]),
        says("They look."),
        gate.hold(json!({"agent": "second", "events": [{"thinking": "hm"}]})),
        json!({"agent": "second", "expect": {"last_user_contains": "there is no report"},
               "events": [{"text": "Now."}]}),
        gate.hold(json!({"agent": "never", "events": []})),
        json!({"agent": "never", "events": [{"text": "  "}]}),
        gate.hold(json!({"agent": "refusal", "events": [], "stop": "refusal"})),
        says("Seen."),
    ]));
    h.send("go").unwrap();
    h.turn();
    gate.open();
    h.end_of_turn(2);
    let tasks = h.tasks();
    let errors = tasks.iter().map(|task| task.agent.clone().unwrap().error);
    assert_eq!(
        errors.collect::<Vec<_>>(),
        [
            None,
            Some("it wrote no report".into()),
            Some("the model refused to answer".into())
        ]
    );
    assert_eq!(tasks[0].agent.as_ref().unwrap().requests, 2);
    assert!(h.heard()[1].contains("Its report:\nNow."));
}

#[test]
fn at_its_limit_it_is_asked_for_the_report_and_its_calls_are_refused() {
    let gate = Gate::new();
    let ls = |title: &str, id: &str| json!({"agent": title, "events": [call(id, "ls", json!({}))]});
    let asked = |title: &str, reply: serde_json::Value| {
        json!({"agent": title, "expect": {"last_user_contains": "You have reached its limit of 2 requests"},
               "events": reply})
    };
    let limits = Limits {
        requests: 2,
        ..Limits::default()
    };
    let mut lines = vec![
        calls(&[
            start("a", "obeys"),
            start("b", "tries"),
            start("c", "never"),
        ]),
        says("They look."),
        gate.hold(ls("obeys", "l1")),
        ls("obeys", "l2"),
        asked("obeys", json!([{"text": "So far: this."}])),
        gate.hold(ls("tries", "l1")),
        ls("tries", "l2"),
        asked(
            "tries",
            json!([{"text": "Just one more."}, call("w", "ls", json!({}))]),
        ),
        json!({"agent": "tries", "expect": {"tool_results": ["w"], "tool_result_contains": "Write your report now"},
               "events": [{"text": "Fine."}]}),
        says("Seen."),
    ];
    for i in 0..5 {
        let line = ls("never", &format!("n{i}"));
        lines.push(if i == 0 { gate.hold(line) } else { line });
    }
    let mut h = Harness::limited(&lines, limits);
    h.send("go").unwrap();
    h.turn();
    gate.open();
    h.end_of_turn(2);
    let tasks = h.tasks();
    let agent = |i: usize| tasks[i].agent.clone().unwrap();
    let limit = Some(Limit::Requests);
    assert_eq!((agent(0).limit, agent(0).error), (limit, None));
    assert_eq!(
        (agent(1).limit, agent(1).error, agent(1).requests),
        (limit, None, 4)
    );
    assert_eq!(agent(2).requests, 5);
    assert_eq!(
        agent(2).error.unwrap(),
        "it reached its limit of 2 requests without writing a report"
    );
    let heard = &h.heard()[1];
    assert!(
        heard
            .contains("Agent 1 finished after 0s, at its limit of requests: the report is partial")
    );
    assert!(heard.contains("Its report:\nSo far: this.") && heard.contains("Its report:\nFine."));
}

#[test]
fn time_is_a_limit_too_and_a_request_that_hangs_is_given_up() {
    let gate = Gate::new();
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        time: Duration::from_millis(1),
        extra: Duration::from_secs(2),
        ..Limits::default()
    };
    let mut h = Harness::limited(
        &[
            calls(&[start("a", "slow"), start("b", "hangs")]),
            says("They look."),
            gate.hold(
                json!({"agent": "slow", "events": [{"pause_ms": 20}, call("l", "ls", json!({}))]}),
            ),
            json!({"agent": "slow", "expect": {"last_user_contains": "limit of 0 minutes"},
                   "events": [{"text": "This much."}]}),
            when("hangs", &dir.path().join("never"), "Never."),
            says("Seen."),
        ],
        limits,
    );
    h.send("go").unwrap();
    h.turn();
    gate.open();
    h.end_of_turn(2);
    let tasks = h.tasks();
    let agent = |i: usize| tasks[i].agent.clone().unwrap();
    assert_eq!((agent(0).limit, agent(0).error), (Some(Limit::Time), None));
    assert_eq!(agent(1).limit, Some(Limit::Time));
    assert!(agent(1).error.unwrap().contains("without writing a report"));
}

#[test]
fn a_long_report_is_cut_and_the_task_tool_has_all_of_it() {
    let gate = Gate::new();
    let long = format!("START {} END", "word ".repeat(4000));
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[start("a", "long")]),
        says("It looks."),
        gate.hold(json!({"agent": "long", "events": [{"text": long}]})),
        json!({"expect": {"last_user_contains": "`task` with action output and id 1 has all of it]"},
               "events": [call("t", "task", json!({"action": "output", "id": 1}))]}),
        json!({"expect": {"tool_result_contains": " END"}, "events": [{"text": "All."}]}),
    ]));
    h.send("go").unwrap();
    h.turn();
    gate.open();
    assert_eq!(ended(&h.end_of_turn(2)), (Outcome::Completed, None));
    let told = &h.heard()[1];
    assert!(told.contains("START") && !told.contains(" END") && told.chars().count() < 17_000);
}

/// What a sub-agent asks for doesn't exist for it, whatever it is called
#[test]
fn it_cannot_write_run_or_start_anything() {
    let gate = Gate::new();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("made");
    let path = file.to_str().unwrap();
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[start("a", "tries")]),
        says("It looks."),
        gate.hold(json!({"agent": "tries", "events": [
            call("c1", "write_file", json!({"path": path, "content": "x"})),
            call("c2", "bash", json!({"command": format!("touch {path}")})),
            call("c3", "bash", json!({"command": format!("rm -rf {path}")})),
            call("c4", "edit_file", json!({"path": "Cargo.toml", "edits": [{"old_string": "capy", "new_string": "x"}]})),
            call("c5", "agent", json!({"title": "deeper", "prompt": "go"})),
            call("c6", "task", json!({"action": "stop", "id": 1})),
            call("c7", "mcp__x__y", json!({})),
            call("c8", "ls", json!({})),
        ]})),
        json!({"agent": "tries",
               "expect": {"tool_results": ["c1", "c2", "c3", "c4", "c5", "c6", "c7", "c8"],
                          "tool_result_contains": "Error: no tool named edit_file"},
               "events": [{"text": "I can only read."}]}),
        says("Seen."),
    ]));
    h.send("go").unwrap();
    h.turn();
    gate.open();
    h.end_of_turn(2);
    assert!(!file.exists());
    let tasks = h.tasks();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].agent.as_ref().unwrap().error, None);
    let refused = |step: &&Step| matches!(step, Step::Call { result: Some(result), .. } if result.starts_with("✗ Error: no tool named "));
    assert_eq!(h.output(1).2.iter().filter(refused).count(), 7);
}

/// A session as `capy -p` has it
fn without_a_user(script: &[serde_json::Value], max_requests: Option<u32>) -> Harness {
    let model = leak(scripted::model(&self::script(script)).unwrap());
    let mut config = config(model);
    config.approval = ApprovalPolicy::DenyContinue;
    config.max_requests = max_requests;
    Harness::new(config)
}

/// How often each kind of event came
fn count(events: &[Event], name: &str) -> usize {
    names(events).iter().filter(|n| *n == name).count()
}

#[test]
fn a_run_without_a_user_waits_for_them_in_its_turn() {
    let gate = Gate::new();
    let mut h = without_a_user(
        &[
            json!({"expect": {"tools": ["agent", "task", "bash"]}, "events": [start("a", "one"), start("b", "two")]}),
            says("They look."),
            gate.hold(json!({"agent": "one", "events": [{"text": "First."}]})),
            gate.hold(json!({"agent": "two", "error": {"status": 401, "message": "no key"}})),
            json!({"expect": {"last_user_contains": "Its report:\nFirst.", "messages": 6},
                   "events": [start("c", "three")]}),
            // This one has nothing to wait for: its report is there with the next request, or after the reply
            json!({"agent": "three", "events": [{"text": "Third."}]}),
            says("Soon."),
            says("All of it."),
        ],
        None,
    );
    let guide = crate::tools::AGENT_GUIDE;
    assert!(h.client.system_prompt().ends_with(guide));
    h.send("go").unwrap();
    h.until(|event| matches!(event, Event::Reply { text, .. } if text == "They look."));
    h.now();
    assert_eq!(h.client.state(), State::Running);
    gate.open();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    let mut told = told(&events);
    told[0].1.sort();
    assert_eq!(told, [(1, vec![1, 2]), (1, vec![3])]);
    let heard = h.heard();
    assert!(heard[1].contains("failed after") && heard[1].contains("no key"));
    h.stays_idle();
}

#[test]
fn a_run_without_a_user_stops_them_when_it_ends_early() {
    let dir = tempfile::tempdir().unwrap();
    let never = dir.path().join("never");
    let looks = json!({"agent": "x", "events": [
        {"usage": {"input": 500}}, call("l", "ls", json!({}))]});
    let script = |rest: &[serde_json::Value]| {
        let mut lines = vec![
            calls(&[start("a", "x")]),
            looks.clone(),
            when("x", &never, "Never."),
        ];
        lines.extend_from_slice(rest);
        lines
    };
    let busy = |event: &Event| {
        matches!(event, Event::TaskProgress { task }
        if task.agent.as_ref().is_some_and(|agent| agent.requests == 2))
    };
    let stopped = |events: &[Event], by: StoppedBy| {
        let at = |name: &str| position(events, name);
        // What it used is part of the turn
        assert!(at("task_ended") < at("turn_ended"));
        assert_eq!(count(events, "task_ended"), 1);
        let task = events.iter().find_map(|event| match event {
            Event::TaskEnded { task } => Some(task.clone()),
            _ => None,
        });
        let task = task.unwrap();
        assert_eq!(
            (task.state, task.stopped_by),
            (TaskState::Stopped, Some(by))
        );
        assert_eq!(task.agent.unwrap().usage.input, 500);
    };

    // The user, while the turn waits
    let mut h = without_a_user(&script(&[says("It looks.")]), None);
    h.send("go").unwrap();
    h.until(busy);
    h.client.blocking(Command::TurnCancel).unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Cancelled, None));
    stopped(&events, StoppedBy::User);

    // The limit: the turn doesn't wait for reports that the model couldn't read
    let go = dir.path().join("go");
    let last = json!({"events": [{"wait_for_file": go}, {"text": "It looks."}]});
    let mut h = without_a_user(&script(&[last]), Some(2));
    h.send("go").unwrap();
    h.until(busy);
    open_gate(&go);
    let events = h.turn();
    let error = "stopped: reached --max-turns 2".to_string();
    assert_eq!(ended(&events), (Outcome::Failed, Some(error)));
    stopped(&events, StoppedBy::Quit);

    // An error of the main agent
    let go = dir.path().join("go on");
    let error =
        json!({"events": [{"wait_for_file": go}], "error": {"status": 401, "message": "no key"}});
    let mut h = without_a_user(&script(&[error]), None);
    h.send("go").unwrap();
    h.until(busy);
    open_gate(&go);
    let events = h.turn();
    assert_eq!(ended(&events).0, Outcome::Failed);
    stopped(&events, StoppedBy::Quit);
}

#[test]
fn a_run_in_a_users_thread_waits_for_its_own_only() {
    let dir = tempfile::tempdir().unwrap();
    let (gate, never) = (dir.path().join("gate"), dir.path().join("never"));
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[start("a", "the user's")]),
        says("It looks."),
        when("the user's", &never, "Never."),
        calls(&[start("b", "its own")]),
        says("It looks too."),
        when("its own", &gate, "Here."),
        json!({"expect": {"last_user_text": "how far?"}, "events": [{"text": "Not there yet."}]}),
        json!({"expect": {"last_user_contains": "Its report:\nHere."}, "events": [{"text": "Done."}]}),
    ]));
    h.send("go").unwrap();
    h.turn();
    let print = TurnSend {
        approval: Some(ApprovalPolicy::DenyContinue),
        ..TurnSend::text("a script's task")
    };
    h.client.blocking(Command::TurnSend(print)).unwrap();
    h.until(|event| matches!(event, Event::Reply { text, .. } if text == "It looks too."));
    // Somebody else writes meanwhile. The model answers at once, and the turn goes on waiting
    let steer = Command::TurnSteer(TurnSend::text("how far?"));
    h.client.blocking(steer).unwrap();
    h.until(|event| matches!(event, Event::Reply { text, .. } if text == "Not there yet."));
    open_gate(&gate);
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(told(&events), [(2, vec![2])]);
    assert_eq!(h.tasks()[0].state, TaskState::Running);
}

#[test]
fn esc_leaves_them_running_and_their_ends_start_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (gate, never) = (dir.path().join("gate"), dir.path().join("never"));
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[start("a", "x")]),
        json!({"events": [{"text": "Hm"}, {"wait_for_file": never}]}),
        when("x", &gate, "Here."),
        json!({"expect": {"last_user_text": "go on"}, "events": [{"text": "Yes."}]}),
    ]));
    h.send("go").unwrap();
    h.until(|event| matches!(event, Event::TextDelta { .. }));
    h.client.blocking(Command::TurnCancel).unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Cancelled, None));
    assert_eq!(h.tasks()[0].state, TaskState::Running);
    open_gate(&gate);
    end_of(&mut h, 1);
    h.stays_idle();
    h.send("go on").unwrap();
    let events = h.end_of_turn(2);
    assert_eq!(told(&events), [(2, vec![1])]);
    assert!(h.heard()[1].contains("Its report:\nHere."));
}

#[test]
fn a_steer_and_a_queued_message_go_to_the_main_agent() {
    let dir = tempfile::tempdir().unwrap();
    let (gate, go) = (dir.path().join("gate"), dir.path().join("go"));
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [start("a", "x"), {"wait_for_file": go}]}),
        json!({"expect": {"last_user_text": "also this"}, "events": [{"text": "Yes."}]}),
        json!({"expect": {"last_user_text": "then that"}, "events": [{"text": "Done."}]}),
        json!({"agent": "x", "expect": {"messages": 1}, "events": [{"wait_for_file": gate}, {"text": "Here."}]}),
        json!({"expect": {"last_user_contains": "Its report:\nHere."}, "events": [{"text": "Seen."}]}),
    ]));
    h.send("go").unwrap();
    h.until(|event| matches!(event, Event::ToolCallStarted { .. }));
    let steer = Command::TurnSteer(TurnSend::text("also this"));
    h.client.blocking(steer).unwrap();
    let queue = Command::TurnQueue(TurnSend::text("then that"));
    h.client.blocking(queue).unwrap();
    open_gate(&go);
    h.end_of_turn(2);
    open_gate(&gate);
    assert_eq!(told(&h.end_of_turn(3)), [(3, vec![1])]);
}

#[test]
fn the_model_stops_one_and_hears_of_it_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[start("a", "x")]),
        calls(&[call("t", "task", json!({"action": "stop", "id": 1}))]),
        json!({"expect": {"tool_result_contains": "Agent 1 was stopped after"}, "events": [{"text": "Stopped."}]}),
        when("x", &dir.path().join("never"), "Never."),
    ]));
    h.send("go").unwrap();
    h.turn();
    let task = h.tasks().remove(0);
    assert_eq!(task.stopped_by, Some(StoppedBy::Model));
    h.stays_idle();
}

#[test]
fn the_user_can_have_another_model_for_it() {
    let gate = Gate::new();
    let small = [
        gate.hold(json!({"agent": "x", "events": [{"text": "Small."}, {"usage": {"input": 500, "output": 50}}]})),
        gate.hold(json!({"agent": "y", "events": [{"text": "Small too."}, {"usage": {"input": 500}}]})),
    ];
    let name = "test/small-model";
    let lines = [
        calls(&[
            start_with("a", "x", name),
            start_with("b", "y", "small-model"),
            start_with("c", "z", "haiku"),
            start_with("d", "z", "elsewhere/big"),
            start_with("e", "own", ""),
        ]),
        json!({"expect": {"tool_results": ["a", "b", "c", "d", "e"],
                          "tool_result_contains": format!("Started as agent 1 with {name}. ")},
               "events": [{"text": "They look."}]}),
        gate.hold(json!({"agent": "own", "events": [{"text": "Same."}, {"usage": {"input": 7}}]})),
        says("Seen."),
    ];
    let mut other = scripted::model_named("small-model", &script(&small)).unwrap();
    other.price.input = Some(0.5);
    other.price.output = Some(0.5);
    other.efforts = &["low", "high"];
    other.effort = Some("low");
    let mut keyless = scripted::model("{}").unwrap();
    (keyless.provider, keyless.id) = ("elsewhere".into(), "big".into());
    keyless.api = llm::Api::OpenAiCompletions;
    let main = scripted::model(&script(&lines)).unwrap();
    let registry: &'static Registry = Box::leak(Box::new(Registry::of(vec![main, other, keyless])));
    let models = [&registry.models[0], &registry.models[1]];
    let mut config = config(models[0]);
    config.registry = registry;
    let mut h = Harness::new(config);
    h.send("use the small one").unwrap();
    let mut events = h.turn();
    gate.open();
    events.extend(h.end_of_turn(2));
    let failed: Vec<String> = results(&h.client.history())
        .into_iter()
        .map(|(_, text)| text)
        .filter(|text| text.starts_with("Error"))
        .collect();
    assert_eq!(failed.len(), 2, "{failed:?}");
    let names = format!("{}, {}", models[1].name(), models[0].name());
    assert!(failed[0].starts_with("Error: capy knows no model `haiku`, so nothing was started."));
    assert!(
        failed[1]
            .starts_with("Error: capy has no API key for `elsewhere/big`, so nothing was started.")
    );
    assert!(
        failed.iter().all(|text| text.contains(&names)),
        "{failed:?}"
    );
    let agents: Vec<_> = h.tasks().into_iter().map(|t| t.agent.unwrap()).collect();
    assert_eq!(agents.len(), 3);
    assert_eq!(
        (agents[0].model.clone(), agents[0].other_model),
        (models[1].name(), true)
    );
    assert_eq!(agents[0].effort.as_deref(), Some("low"));
    assert_eq!(
        (agents[2].model.clone(), agents[2].other_model),
        (models[0].name(), false)
    );
    // Each model's tokens at its own price
    let usage = |events: &[Event]| -> Vec<(String, u64, Option<f64>)> {
        let of_agents = events.iter().filter_map(|event| match event {
            Event::Usage {
                model,
                usage,
                price,
                agent: Some(_),
                ..
            } => Some((model.clone(), usage.total(), price.input)),
            _ => None,
        });
        let mut rows: Vec<_> = of_agents.collect();
        rows.sort_by_key(|row| row.1);
        rows
    };
    assert_eq!(
        usage(&events),
        [
            (models[0].name(), 7, Some(1.0)),
            (models[1].name(), 500, Some(0.5)),
            (models[1].name(), 550, Some(0.5)),
        ]
    );
    let rows = h.now().agents_usage;
    let total = |model: &Model| {
        rows.iter()
            .find(|r| r.model == model.name())
            .unwrap()
            .usage
            .total()
    };
    assert_eq!((total(models[0]), total(models[1])), (7, 1050));
}

#[test]
fn a_thread_keeps_its_agents_and_a_crash_interrupts_them() {
    let (dir, store) = temp_store();
    let gate = Gate::new();
    let never = dir.path().join("never");
    let model = leak(
        scripted::model(&script(&[
            calls(&[start("a", "done"), start("b", "half")]),
            says("They look."),
            gate.hold(json!({"agent": "done", "events": [{"text": "All of it."}, {"usage": {"input": 100}}]})),
            json!({"agent": "half", "events": [{"text": "Half of it"}, call("l", "ls", json!({})),
                                               {"usage": {"input": 40}}]}),
            when("half", &never, "Never."),
            json!({"expect": {"last_user_text": "after the crash"}, "events": [{"text": "I see."}]}),
            json!({"expect": {"last_user_text": "after the quit"}, "events": [{"text": "I see."}]}),
        ]))
        .unwrap(),
    );
    let mut h = Harness::new(in_store(model, &store));
    h.send("go").unwrap();
    let id = thread_of(&h.turn_envelopes());
    gate.open();
    end_of(&mut h, 1);
    let agents = store.home().agents_dir(id);
    let journal = agents.join("2/journal.jsonl");
    crate::shell::tests::eventually("the call is in its journal", || {
        std::fs::read_to_string(&journal).is_ok_and(|text| text.contains("\"tool_result\""))
    });
    // They are no threads
    assert_eq!(store.list().unwrap().len(), 1);
    let (_, _, live) = h.output(1);

    let crashed = dir.path().join("crashed");
    copy(&dir.path().join("capy/threads"), &crashed.join("threads"));
    let after = ThreadStore::new(Home::new(crashed));
    let mut later = reopen(model, &after, id);
    let tasks = later.tasks();
    assert_eq!(tasks[0].state, TaskState::Finished);
    let half = &tasks[1];
    assert_eq!(
        (half.state, half.stopped_by),
        (TaskState::Stopped, Some(StoppedBy::Crash))
    );
    assert_eq!(half.agent.as_ref().unwrap().usage.total(), 40);
    let snapshot = later.now();
    assert_eq!(snapshot.agents_usage[0].usage.total(), 140);
    // The page looks as it did
    assert_eq!(later.output(1).2, live);
    let titles: Vec<_> = later.output(2).2;
    assert!(
        matches!(&titles[2], Step::Call { title, result: Some(_) } if title == "ls  ."),
        "{titles:?}"
    );
    later.client.drain();
    later.stays_idle();
    later.send("after the crash").unwrap();
    assert_eq!(told(&later.turn()), [(2, vec![1, 2])]);
    let heard = later.heard();
    assert!(heard[1].contains("Its report:\nAll of it."));
    assert!(heard[1].contains(
        "Agent 2 was interrupted because capy stopped while it ran.\nTitle: half\nThe last thing \
                               it wrote, which is not a report:\nHalf of it"
    ));
    later.close();
    let later = reopen(model, &after, id);
    assert_eq!(later.tasks()[1].stopped_by, Some(StoppedBy::Crash));
    later.close();

    h.close();
    let mut h = reopen(model, &store, id);
    assert_eq!(h.tasks()[1].stopped_by, Some(StoppedBy::Quit));
    h.client.drain();
    h.send("after the quit").unwrap();
    assert_eq!(told(&h.turn()), [(2, vec![1, 2])]);
    h.close();

    // An older version takes a `task_started` without an end for a command that was lost, so there is none
    let read = journal::read_records(&store.home().journal_file(id)).unwrap();
    let types: Vec<String> = read
        .records
        .iter()
        .map(|record| {
            serde_json::to_value(record).unwrap()["type"]
                .as_str()
                .unwrap()
                .into()
        })
        .collect();
    let count = |name: &str| types.iter().filter(|t| *t == name).count();
    assert_eq!((count("agent_started"), count("agent_ended")), (2, 2));
    assert_eq!((count("task_started"), count("task_ended")), (0, 0));
    // They go with the thread
    store.remove(id).unwrap();
    assert!(!agents.exists());
}

#[test]
fn a_thread_that_is_not_saved_keeps_everything_in_memory() {
    let gate = Gate::new();
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[start("a", "x")]),
        says("It looks."),
        gate.hold(json!({"agent": "x", "events": [{"text": "Here."}]})),
        says("Seen."),
    ]));
    h.send("go").unwrap();
    h.turn();
    gate.open();
    h.end_of_turn(2);
    let (task, output, steps) = h.output(1);
    assert_eq!((task.state, steps.len()), (TaskState::Finished, 2));
    assert_eq!(output, "Do this: x\n\nHere.");
}

#[test]
fn a_checkpoint_says_which_agents_there_are() {
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"events": [{"text": "long ".repeat(4000)}, start("a", "done"), start("b", "runs")]}),
        says("They look."),
        json!({"agent": "done", "events": [{"text": "Here."}]}),
        when("runs", &gate, "There."),
        json!({"events": [{"text": "<summary>\n## Goal\nFind it\n</summary>"}]}),
        json!({"expect": {"last_user_contains": "Its report:\nThere."}, "events": [{"text": "Seen."}]}),
    ]));
    h.send("go").unwrap();
    h.turn();
    if h.tasks()[0].state == TaskState::Running {
        end_of(&mut h, 1);
    }
    h.client
        .blocking(Command::ThreadCompact { focus: None })
        .unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    let checkpoint = h.heard().remove(0);
    assert!(
        checkpoint.contains("- Agent 1 (explore) finished after 0s: done"),
        "{checkpoint}"
    );
    assert!(checkpoint.contains("- Agent 2 (explore) is running for "));
    assert!(!checkpoint.contains("Background tasks that run now"));
    open_gate(&gate);
    h.end_of_turn(3);
}

#[test]
fn a_session_with_an_agent_is_neither_replaced_nor_ended_without_force() {
    let (dir, store) = temp_store();
    let model = leak(
        scripted::model(&script(&[
            calls(&[start("a", "x")]),
            says("It looks."),
            when("x", &dir.path().join("never"), "Never."),
        ]))
        .unwrap(),
    );
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let session = Session::spawn(in_store(model, &store), runtime.handle());
    runtime.block_on(async {
        let send = Command::TurnSend(TurnSend::text("start"));
        session.request(send).await.unwrap();
        let mut status = session.status();
        let working = |s: &Status| s.state == State::Idle && s.tasks == 1;
        let wait = status.wait_for(working);
        tokio::time::timeout(Duration::from_secs(20), wait)
            .await
            .expect("the turn ends")
            .unwrap();
        assert_eq!(session.freeze().await, Freeze::Busy);
        assert!(!session.close_if_unattended().await);
        let stop = |force| session.request(Command::DaemonShutdown { force });
        assert_eq!(stop(false).await.unwrap_err().code, ErrorCode::Busy);
        let stopped = Command::TaskStop { id: 1 };
        session.request(stopped).await.unwrap();
        status.wait_for(|s| s.tasks == 0).await.unwrap();
        assert!(matches!(session.freeze().await, Freeze::Frozen { .. }));
    });
}

#[test]
fn clients_hear_what_it_does() {
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[start("a", "x")]),
        says("It looks."),
        json!({"agent": "x", "events": [{"text": "Wri"}, {"wait_for_file": gate}, {"text": "ting"}]}),
        says("Seen."),
    ]));
    h.send("go").unwrap();
    let writes = |event: &Event| {
        matches!(event, Event::TaskProgress { task }
            if task.agent.as_ref().unwrap().doing.as_deref() == Some("writing"))
    };
    let events = h.until(writes);
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, Event::TextDelta { text } if text == "Wri"))
    );
    assert!(!events.last().unwrap().is_durable());
    open_gate(&gate);
    h.end_of_turn(2);
}
