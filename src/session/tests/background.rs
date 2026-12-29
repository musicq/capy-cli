//! Commands in the background: steering that moves one there, how the model hears of their end, and what happens to them
//! when the session ends

use std::path::Path;

use super::*;
use crate::session::handover::Freeze;
use crate::shell::tests::{eventually, is_asleep, is_running, long_sleep};
use crate::tasks::{StoppedBy, TaskState};

fn background(id: &str, command: &str) -> serde_json::Value {
    let arguments = json!({"command": command, "background": true});
    json!({"tool_call": {"id": id, "name": "bash", "arguments": arguments}})
}

fn calls(calls: &[serde_json::Value]) -> serde_json::Value {
    json!({"events": calls})
}

pub(super) fn says(text: &str) -> serde_json::Value {
    json!({"events": [{"text": text}]})
}

/// A command that ends when this file exists
fn until(file: &Path) -> String {
    format!(
        "echo begin; until [ -e {} ]; do sleep 0.02; done; echo end",
        file.display()
    )
}

pub(super) fn open_gate(file: &Path) {
    std::fs::write(file, "").unwrap();
}

/// The tasks each message that isn't the user's is about, with its turn
pub(super) fn told(events: &[Event]) -> Vec<(u64, Vec<u64>)> {
    let told = events.iter().filter_map(|event| match event {
        Event::UserMessage { turn, tasks, .. } if !tasks.is_empty() => Some((*turn, tasks.clone())),
        _ => None,
    });
    told.collect()
}

pub(super) fn position(events: &[Event], name: &str) -> usize {
    let names = names(events);
    let at = names.iter().position(|n| n == name);
    at.unwrap_or_else(|| panic!("no {name} in {names:?}"))
}

impl Harness {
    pub(super) fn tasks(&self) -> Vec<TaskInfo> {
        match self.client.blocking(Command::TaskList) {
            Ok(Response::Tasks { tasks }) => tasks,
            other => panic!("{other:?}"),
        }
    }

    pub(super) fn end_of_turn(&mut self, number: u64) -> Vec<Event> {
        self.until(|event| matches!(event, Event::TurnEnded { turn, .. } if *turn == number))
    }

    fn task_ended(&mut self) -> Vec<Event> {
        self.until(|event| matches!(event, Event::TaskEnded { .. }))
    }

    /// Nothing starts by itself
    pub(super) fn stays_idle(&mut self) {
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(self.client.state(), State::Idle);
        let events = self.client.drain();
        assert!(
            !names(&events).contains(&"turn_started".into()),
            "{events:?}"
        );
    }
}

#[test]
fn the_end_of_a_background_command_starts_a_turn() {
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[background("c1", &until(&gate))]),
        json!({"expect": {"tool_results": ["c1"], "tool_result_contains": "Started as background task 1."},
               "events": [{"text": "It runs."}]}),
        json!({"expect": {"last_user_contains": "Background task 1 finished with exit code 0", "messages": 5},
               "events": [{"text": "It's done."}]}),
    ]));
    h.send("start it").unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert!(position(&events, "task_started") < position(&events, "tool_result"));
    let summary = events.iter().find_map(|event| match event {
        Event::ToolResult { summary, .. } => summary.clone(),
        _ => None,
    });
    assert_eq!(summary.as_deref(), Some("background task 1"));
    // The user can go on, and look at it
    assert_eq!(h.client.state(), State::Idle);
    let tasks = h.tasks();
    assert_eq!((tasks[0].id, tasks[0].state), (1, TaskState::Running));
    eventually("it printed", || {
        let output = h.client.blocking(Command::TaskOutput { id: 1 });
        matches!(output, Ok(Response::TaskOutput { output, .. }) if output == "begin\n")
    });
    open_gate(&gate);
    let events = h.end_of_turn(2);
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(told(&events), [(2, vec![1])]);
    let shown = events.iter().find_map(|event| match event {
        Event::UserMessage { shown, .. } => Some(shown.clone()),
        _ => None,
    });
    assert!(
        shown
            .unwrap()
            .starts_with("Background task 1 finished with exit code 0 after ")
    );
    let gone = h.client.blocking(Command::TaskOutput { id: 2 });
    assert_eq!(gone.unwrap_err().code, ErrorCode::Stale);
}

#[test]
fn a_steer_moves_the_running_command_and_is_answered_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let gate = dir.path().join("gate");
    let never = dir.path().join("never");
    let after = json!({"command": format!("touch {}", never.display())});
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[
            json!({"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": until(&gate)}}}),
            json!({"tool_call": {"id": "c2", "name": "bash", "arguments": after}}),
        ]),
        json!({"expect": {"tool_results": ["c1", "c2"], "last_user_text": "how is it going?"},
               "events": [{"text": "Well."}]}),
        json!({"expect": {"last_user_contains": "The end of its output:\nbegin\nend"},
               "events": [{"text": "Done."}]}),
    ]));
    h.send("convert it").unwrap();
    h.until(|event| matches!(event, Event::Reply { .. }));
    let steer = Command::TurnSteer(TurnSend::text("how is it going?"));
    h.client.blocking(steer).unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    let results = results(&h.client.history());
    assert!(
        results[0]
            .1
            .starts_with("Moved to background as task 1, because"),
        "{results:?}"
    );
    assert!(results[1].1.starts_with("Not run: "));
    assert!(!never.exists());
    assert_eq!(h.tasks()[0].state, TaskState::Running);
    open_gate(&gate);
    let events = h.end_of_turn(2);
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(told(&events), [(2, vec![1])]);
}

#[test]
fn tasks_that_end_together_share_a_turn_and_one_that_ends_during_a_turn_needs_none() {
    let dir = tempfile::tempdir().unwrap();
    let gates = ["a", "b", "c"].map(|name| dir.path().join(name));
    let hold = dir.path().join("hold");
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[
            background("c1", &until(&gates[0])),
            background("c2", &until(&gates[1])),
            background("c3", &until(&gates[2])),
        ]),
        says("They run."),
        json!({"expect": {"last_user_contains": "Background task 2 finished"}, "events": [
            {"text": "Two are done."},
            {"wait_for_file": hold},
            {"tool_call": {"id": "c4", "name": "bash", "arguments": {"command": "echo hi"}}},
        ]}),
        json!({"expect": {"tool_results": ["c4"], "last_user_contains": "Background task 3 finished"},
               "events": [{"text": "All are."}]}),
    ]));
    h.send("start").unwrap();
    h.turn();
    open_gate(&gates[0]);
    open_gate(&gates[1]);
    let mut events = h.until(|event| matches!(event, Event::TextDelta { .. }));
    open_gate(&gates[2]);
    events.extend(h.task_ended());
    open_gate(&hold);
    events.extend(h.end_of_turn(2));
    assert_eq!(ended(&events), (Outcome::Completed, None));
    let mut told = told(&events);
    told[0].1.sort();
    assert_eq!(told, [(2, vec![1, 2]), (2, vec![3])]);
    h.stays_idle();
}

#[test]
fn a_task_the_user_stopped_waits_for_the_next_message() {
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[background("c1", &long_sleep())]),
        says("It runs."),
        json!({"expect": {"last_user_text": "ok"}, "events": [{"text": "Ok."}]}),
    ]));
    h.send("start").unwrap();
    h.turn();
    let stopped = h.client.blocking(Command::TaskStop { id: 1 });
    assert!(matches!(stopped, Ok(Response::Task { .. })));
    let events = h.task_ended();
    assert!(matches!(events.last(), Some(Event::TaskEnded { task })
        if task.state == TaskState::Stopped && task.stopped_by == Some(StoppedBy::User)));
    h.stays_idle();
    h.send("ok").unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    // Told before what the user says
    assert_eq!(told(&events), [(2, vec![1])]);
}

#[test]
fn the_model_reads_and_stops_a_task_itself() {
    let sleep = long_sleep();
    let task = |id: &str, arguments| json!({"tool_call": {"id": id, "name": "task", "arguments": arguments}});
    let (mut h, _) = Harness::scripted(&script(&[
        json!({"expect": {"tools": ["read_file", "ls", "glob", "grep", "edit_file", "write_file", "bash", "task"]},
               "events": [background("c1", &format!("echo up; {sleep}"))]}),
        // The time lets it print
        json!({"events": [{"pause_ms": 300}, task("c2", json!({"action": "output", "id": 1}))]}),
        calls(&[task("c3", json!({"action": "stop", "id": 1}))]),
        calls(&[task("c4", json!({"action": "stop", "id": 1}))]),
        says("Stopped."),
    ]));
    h.send("start").unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
    let results = results(&h.client.history());
    assert!(
        results[1]
            .1
            .starts_with("Background task 1 is running for "),
        "{results:?}"
    );
    assert!(results[1].1.ends_with("Its output:\nup"));
    assert!(
        results[2]
            .1
            .starts_with("Background task 1 was stopped after ")
    );
    assert!(
        results[3]
            .1
            .starts_with("Error: Background task 1 isn't running")
    );
    assert!(!is_running(&sleep));
    // It knows already
    h.stays_idle();
}

/// Cancel and steer in every order around the moment a command is moved
#[test]
fn a_cancel_races_with_the_move() {
    std::thread::scope(|scope| {
        for step in 0..12u64 {
            scope.spawn(move || {
                let sleep = long_sleep();
                let (mut h, _) = Harness::scripted(&script(&[
                    bash_call("c1", &format!("{sleep} | cat")),
                    // Slow, so the cancel also comes during the answer
                    json!({"events": [{"text": "a"}, {"pause_ms": 60000}]}),
                    json!({"expect": {"last_user_text": "go on"}, "events": [{"text": "Ok."}]}),
                    json!({"events": [{"text": "Ok."}]}),
                ]));
                h.send("start").unwrap();
                h.until(|event| matches!(event, Event::Reply { .. }));
                h.client
                    .blocking(Command::TurnSteer(TurnSend::text("steer")))
                    .unwrap();
                std::thread::sleep(Duration::from_millis(950 + step * 10));
                h.client.blocking(Command::TurnCancel).unwrap();
                let tasks = h.tasks();
                let result = results(&h.client.history()).remove(0).1;
                if tasks.is_empty() {
                    assert_eq!(result, "Cancelled by the user");
                    eventually("the command is gone", || !is_running(&sleep));
                } else {
                    assert!(result.contains("background"), "{result}");
                    eventually("it runs", || is_asleep(&sleep));
                }
                let events = h.client.drain();
                let said = events
                    .iter()
                    .any(|e| matches!(e, Event::UserMessage { shown, .. } if shown == "steer"));
                let Ok(Response::Queue { messages }) = h.client.blocking(Command::QueueList) else {
                    panic!("no list");
                };
                assert_eq!(messages.len(), usize::from(!said));
                h.close();
                eventually("nothing is left", || !is_running(&sleep));
            });
        }
    });
}

/// The model is never told that a command was cancelled when it runs in the background
#[test]
fn a_cancel_races_with_the_start() {
    let text = script(&[calls(&[background("c1", "sleep 30")]), says("It runs.")]);
    let mut started = 0;
    for step in 0..60 {
        let (h, _) = Harness::scripted(&text);
        h.send("start").unwrap();
        // From before the reply to after the result
        std::thread::sleep(Duration::from_micros(step * 250));
        h.client.blocking(Command::TurnCancel).unwrap();
        let results = results(&h.client.history());
        let tasks = h.tasks();
        started += tasks.len();
        if let Some((_, result)) = results.first() {
            assert_eq!(result.contains("background"), !tasks.is_empty(), "{result}");
            assert!(tasks.iter().all(|task| task.stopped_by.is_none()));
        } else {
            // The cancel came before the reply, so it holds for the command too
            eventually("nothing runs", || {
                let tasks = h.tasks();
                tasks.iter().all(|task| task.state == TaskState::Stopped)
            });
        }
        h.close();
    }
    assert!(started > 0);
}

#[test]
fn a_model_that_keeps_starting_tasks_is_stopped_at_some_point() {
    let mut lines = Vec::new();
    for _ in 0..10 {
        // Not before the turn that starts it is over
        lines.push(calls(&[background("c", "sleep 0.5")]));
        lines.push(says("Another one."));
    }
    let (mut h, _) = Harness::scripted(&script(&lines));
    h.send("start").unwrap();
    // The user's turn and MAX_ALONE more
    h.end_of_turn(4);
    let told = |event: &Event| {
        matches!(
            event,
            Event::Notice {
                show: Show::Message,
                ..
            }
        )
    };
    let seen = h.until(told);
    let Some(Event::Notice { text, .. }) = seen.last() else {
        panic!("{seen:?}");
    };
    assert!(text.contains("The last 3 replies") && text.contains("send a message to go on"));
    h.stays_idle();
    h.send("go on").unwrap();
    h.end_of_turn(8);
    h.until(told);
    h.stays_idle();
}

#[test]
fn after_a_cancel_the_tasks_that_ended_before_it_start_nothing() {
    let (mut h, _) = Harness::scripted(&script(&[
        calls(&[background("c1", "true")]),
        json!({"events": [{"text": "a"}, {"pause_ms": 60000}]}),
        json!({"expect": {"last_user_text": "ok"}, "events": [{"text": "Ok."}]}),
    ]));
    h.send("start").unwrap();
    let seen = h.task_ended();
    if !names(&seen).contains(&"text_delta".into()) {
        h.until(|event| matches!(event, Event::TextDelta { .. }));
    }
    h.client.blocking(Command::TurnCancel).unwrap();
    h.turn();
    h.stays_idle();
    h.send("ok").unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
}

#[test]
fn print_mode_has_no_background() {
    let model = leak(
        scripted::model(&script(&[
            json!({"expect": {"tools": ["read_file", "ls", "glob", "grep", "edit_file", "write_file", "bash"]},
                   "events": [background("c1", "true")]}),
            bash_call("c2", "sleep 1.5; echo done"),
            json!({"expect": {"last_user_text": "steer"}, "events": [{"text": "Ok."}]}),
        ]))
        .unwrap(),
    );
    let mut config = config(model);
    config.approval = ApprovalPolicy::DenyContinue;
    let mut h = Harness::new(config);
    h.send("start").unwrap();
    h.until(|event| matches!(event, Event::ToolResult { .. }));
    h.client
        .blocking(Command::TurnSteer(TurnSend::text("steer")))
        .unwrap();
    assert_eq!(ended(&h.turn()), (Outcome::Completed, None));
    let results = results(&h.client.history());
    assert!(results[0].1.contains("aren't available"), "{results:?}");
    // The steer waited for it
    let last = results.last().unwrap();
    assert!(last.0 == "c1" || last.1 == "done\n", "{results:?}");
    assert!(h.tasks().is_empty());
}

pub(super) fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn a_crash_leaves_a_task_unknown_and_a_quit_stops_it() {
    let (dir, store) = temp_store();
    let sleep = long_sleep();
    let model = leak(
        scripted::model(&script(&[
            calls(&[background("c1", &format!("echo up; {sleep}"))]),
            says("It runs."),
            json!({"expect": {"last_user_text": "after the crash"}, "events": [{"text": "Let me check."}]}),
            json!({"expect": {"last_user_text": "after the quit"}, "events": [{"text": "Ok."}]}),
        ]))
        .unwrap(),
    );
    let mut h = Harness::new(in_store(model, &store));
    h.send("start").unwrap();
    let id = thread_of(&h.turn_envelopes());
    eventually("it runs", || is_asleep(&sleep));
    let log = store.home().tasks_dir(id).join("1.log");
    eventually("it printed", || {
        std::fs::read_to_string(&log).is_ok_and(|log| log == "up\n")
    });

    // What is on disk now is what a crash leaves. The task isn't a child of the next process, which mustn't touch it
    let crashed = dir.path().join("crashed");
    copy(&dir.path().join("capy/threads"), &crashed.join("threads"));
    let after = ThreadStore::new(Home::new(crashed));
    let mut later = reopen(model, &after, id);
    let tasks = later.tasks();
    assert_eq!(
        (tasks[0].state, tasks[0].tail.as_str()),
        (TaskState::Unknown, "up")
    );
    // The replay
    later.client.drain();
    later.stays_idle();
    later.send("after the crash").unwrap();
    let events = later.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(told(&events), [(2, vec![1])]);
    let history = later.client.history();
    let notice = history.iter().find_map(|message| match message {
        Message::User(content) => match &content[0] {
            UserContent::Text(text) if text.contains("Background task") => Some(text.clone()),
            _ => None,
        },
        _ => None,
    });
    assert!(notice.unwrap().contains("check before you repeat it"));
    later.close();
    assert!(is_asleep(&sleep));
    // Told once
    let later = reopen(model, &after, id);
    assert_eq!(later.tasks()[0].state, TaskState::Unknown);
    later.close();

    h.close();
    eventually("it is gone", || !is_running(&sleep));
    let mut h = reopen(model, &store, id);
    let task = h.tasks().remove(0);
    assert_eq!(task.stopped_by, Some(StoppedBy::Quit));
    h.client.drain();
    h.send("after the quit").unwrap();
    let events = h.turn();
    assert_eq!(ended(&events), (Outcome::Completed, None));
    assert_eq!(told(&events), [(2, vec![1])]);
}

#[test]
fn a_session_with_a_task_is_neither_replaced_nor_ended_without_force() {
    let (_dir, store) = temp_store();
    let model = leak(
        scripted::model(&script(&[
            calls(&[background("c1", &long_sleep())]),
            says("It runs."),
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
        // Without the task it can be
        let stopped = Command::TaskStop { id: 1 };
        session.request(stopped).await.unwrap();
        status.wait_for(|s| s.tasks == 0).await.unwrap();
        assert!(matches!(session.freeze().await, Freeze::Frozen { .. }));
    });
}
