//! The protocol as a client on the wire sees it: raw JSON lines over an in-memory pipe, against a real session on
//! the scripted model. (The typed client is covered by every session, TUI and headless test: they all go through
//! this connection code.)

use std::collections::VecDeque;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

use super::*;
use crate::llm::{self, scripted};
use crate::paths::Home;
use crate::prompt::SessionPrompt;
use crate::session::{Config, End, Session};
use crate::skills::SkillCatalog;
use crate::thread::ThreadStore;

const SOON: Duration = Duration::from_secs(20);

fn config(lines: &[Value]) -> Config {
    let script: Vec<String> = lines.iter().map(Value::to_string).collect();
    let mut model = scripted::model(&script.join("\n")).unwrap();
    model.efforts = &["low", "high"];
    model.effort = Some("low");
    let mut config = Config::new(
        &llm::REGISTRY,
        SessionPrompt::capture().unwrap(),
        SkillCatalog::default(),
    );
    config.model = Box::leak(Box::new(model));
    config.effort = None;
    config
}

fn session(lines: &[Value]) -> Handle {
    Session::spawn(config(lines), &tokio::runtime::Handle::current())
}

/// A client that only knows JSON lines
struct Raw {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: u64,
    /// Events that came before the reply to a [`call`](Raw::call), still to be read
    early: VecDeque<Value>,
}

impl Raw {
    fn open(session: &Handle, options: Options, pipe: usize) -> Self {
        let (ours, theirs) = tokio::io::duplex(pipe);
        tokio::spawn(serve(theirs, session.clone(), options));
        let (reader, writer) = tokio::io::split(ours);
        Self {
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
            early: VecDeque::new(),
        }
    }

    async fn line(&mut self, value: Value) {
        self.writer
            .write_all(format!("{value}\n").as_bytes())
            .await
            .unwrap();
    }

    /// The next line; None at the end of the connection
    async fn next(&mut self) -> Option<Value> {
        if let Some(early) = self.early.pop_front() {
            return Some(early);
        }
        let mut line = String::new();
        let read = tokio::time::timeout(SOON, self.reader.read_line(&mut line));
        match read.await.expect("a line in time") {
            Ok(n) if n > 0 => Some(serde_json::from_str(&line).unwrap()),
            _ => None,
        }
    }

    /// Lines up to the first that matches, included
    async fn until(&mut self, done: impl Fn(&Value) -> bool) -> Vec<Value> {
        let mut lines = Vec::new();
        loop {
            let line = self
                .next()
                .await
                .unwrap_or_else(|| panic!("the connection ended: {lines:#?}"));
            let last = done(&line);
            lines.push(line);
            if last {
                return lines;
            }
        }
    }

    async fn event(&mut self, name: &str) -> Vec<Value> {
        self.until(|line| line["event"] == name).await
    }

    /// Send a request; its reply. The events before it are kept for `next`: how many of a turn's there are is up to
    /// the timing
    async fn call(&mut self, method: &str, params: Value) -> Value {
        let (events, reply) = self.call_seen(method, params).await;
        self.early = events.into();
        reply
    }

    /// Send a request; every unread event before its reply, and the reply
    async fn call_seen(&mut self, method: &str, params: Value) -> (Vec<Value>, Value) {
        let id = self.next_id;
        self.next_id += 1;
        self.line(json!({"id": id, "method": method, "params": params}))
            .await;
        let mut before = self.until(|line| line["id"] == id).await;
        let reply = before.pop().unwrap();
        (before, reply)
    }

    async fn hello(&mut self, more: Value) -> Value {
        let mut hello = json!({"capy": "hello", "protocol": {"min": 1, "max": 1},
            "client": {"kind": "tui", "version": "0.1.0"}, "capabilities": ["approvals"]});
        for (key, value) in more.as_object().unwrap() {
            hello[key] = value.clone();
        }
        self.line(hello).await;
        self.next().await.expect("an answer to hello")
    }
}

/// Connect; the welcome and everything up to `synced`
async fn attach(session: &Handle, more: Value) -> (Raw, Value, Vec<Value>) {
    let mut raw = Raw::open(session, Options::embedded(), 1 << 20);
    let welcome = raw.hello(more).await;
    assert_eq!(welcome["capy"], "welcome", "{welcome}");
    let replay = raw.event("synced").await;
    (raw, welcome, replay)
}

fn names(lines: &[Value]) -> Vec<&str> {
    lines
        .iter()
        .filter_map(|line| line["event"].as_str())
        .collect()
}

fn seqs(lines: &[Value]) -> Vec<u64> {
    lines
        .iter()
        .filter_map(|line| line["seq"].as_u64())
        .collect()
}

fn durable(lines: &[Value]) -> Vec<Value> {
    lines
        .iter()
        .filter(|line| line["seq"].is_u64())
        .cloned()
        .collect()
}

fn bash(id: &str, command: &str) -> Value {
    json!({"tool_call": {"id": id, "name": "bash", "arguments": {"command": command}}})
}

// ---------------------------------------------------------------------------------------------------------------
// Handshake

#[tokio::test(flavor = "multi_thread")]
async fn welcome_carries_the_version_and_the_snapshot() {
    let session = session(&[]);
    // Unknown fields and capabilities don't matter
    let (_raw, welcome, replay) = attach(
        &session,
        json!({"protocol": {"min": 1, "max": 9}, "capabilities": ["approvals", "telepathy"], "mood": 1}),
    )
    .await;
    assert_eq!(welcome["protocol"], 1);
    assert_eq!(welcome["daemon"]["pid"], std::process::id());
    assert_eq!(welcome["daemon"]["version"], proto::VERSION);
    assert_eq!(
        welcome["capabilities"],
        json!([
            "images", "skills", "mcp", "tasks", "waiting", "compact", "agents", "sandbox", "undo",
            "diff", "command"
        ])
    );
    let thread = &welcome["thread"];
    assert_eq!(thread["state"], "idle");
    assert_eq!(thread["thread_id"], Value::Null);
    assert_eq!(thread["model"]["effort"], "low");
    assert!(thread["workspace_root"].is_string() && thread["skills"].is_array());
    assert_eq!(replay, [json!({"event": "synced", "data": {"turn": null}})]);
}

#[tokio::test(flavor = "multi_thread")]
async fn ranges_that_overlap_agree_and_others_are_told_apart() {
    let session = session(&[]);
    let ranges = |min, max| Options {
        protocol: Range { min, max },
        ..Options::embedded()
    };
    for (daemon, client, agreed) in [
        ((1, 1), (1, 1), Some(1)),
        ((2, 3), (1, 2), Some(2)),
        ((1, 2), (2, 3), Some(2)),
        ((1, 3), (1, 3), Some(3)),
        ((2, 3), (1, 1), None),
        ((1, 1), (2, 3), None),
    ] {
        let mut raw = Raw::open(&session, ranges(daemon.0, daemon.1), 1 << 20);
        let range = json!({"protocol": {"min": client.0, "max": client.1}});
        let answer = raw.hello(range).await;
        match agreed {
            Some(version) => {
                assert_eq!(answer["capy"], "welcome");
                assert_eq!(answer["protocol"], version);
            }
            None => {
                assert_eq!(answer["capy"], "incompatible");
                assert_eq!(
                    answer["protocol"],
                    json!({"min": daemon.0, "max": daemon.1})
                );
                assert_eq!(
                    (&answer["busy"], &answer["will_upgrade"]),
                    (&json!(false), &json!(false))
                );
                let hint = answer["message"].as_str().unwrap();
                let restart = client.1 < daemon.0;
                assert_eq!(hint.contains("Restart capy"), restart, "{hint}");
                assert_eq!(raw.next().await, None);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_that_is_not_a_client_is_closed() {
    let session = session(&[]);
    for first in [
        "GET / HTTP/1.1\r\n",
        "{\"capy\":\"goodbye\"}\n",
        "{\"id\":1,\"method\":\"ping\"}\n",
    ] {
        let mut raw = Raw::open(&session, Options::embedded(), 1 << 20);
        raw.writer.write_all(first.as_bytes()).await.unwrap();
        assert_eq!(raw.next().await, None, "{first}");
    }
    // Garbage after the handshake too; the session doesn't mind
    let (mut raw, ..) = attach(&session, json!({})).await;
    raw.writer.write_all(b"{oops\n").await.unwrap();
    assert_eq!(raw.next().await, None);
    let (mut raw, ..) = attach(&session, json!({})).await;
    assert_eq!(raw.call("ping", json!({})).await["result"], json!({}));
}

// ---------------------------------------------------------------------------------------------------------------
// Requests and events

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_sends_every_kind_of_event_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let risky = format!("rm -rf {}", dir.path().join("nothing-here").display());
    let session = session(&[
        json!({"events": [{"text": "On it."}, bash("c1", &risky), {"usage": {"input": 5, "output": 2}}]}),
        json!({"expect": {"tool_results": ["c1"]}, "events": [{"text": "Done."}]}),
    ]);
    let (mut raw, ..) = attach(&session, json!({})).await;
    let reply = raw
        .call(
            "turn.send",
            json!({"text": "clean up", "client_msg_id": "m1"}),
        )
        .await;
    assert_eq!(reply["result"], json!({"turn": 1}));
    // What the request did arrives before its reply
    assert_eq!(
        names(raw.early.make_contiguous())[..3],
        ["thread_started", "turn_started", "user_message"]
    );
    let mut lines = raw.event("approval_requested").await;
    let asked = lines.last().unwrap()["data"].clone();
    assert_eq!(asked["call_id"], "c1");
    assert!(
        asked["title"].as_str().unwrap().contains("rm -rf"),
        "{asked}"
    );
    assert!(asked["reason"].is_string() && asked["preview"].is_string());
    let reply = raw
        .call(
            "approval.answer",
            json!({"approval_id": asked["approval_id"], "allow": true}),
        )
        .await;
    assert_eq!(reply["result"], json!({}));
    lines.extend(raw.event("turn_ended").await);
    assert_eq!(
        names(&lines),
        [
            "thread_started",
            "turn_started",
            "user_message",
            "request_started",
            "text_delta",
            "tool_call_started",
            "usage",
            "reply",
            "context",
            "approval_requested",
            "approval_resolved",
            "tool_started",
            "tool_result",
            "context",
            "request_started",
            "text_delta",
            "reply",
            "context",
            "turn_ended",
        ]
    );
    let data = |name: &str| {
        let line = lines.iter().find(|line| line["event"] == name).unwrap();
        line["data"].clone()
    };
    assert_eq!(
        data("user_message"),
        json!({"turn": 1, "shown": "clean up", "client_msg_id": "m1"})
    );
    assert_eq!(data("request_started"), json!({"turn": 1, "request": 1}));
    assert_eq!(data("text_delta"), json!({"text": "On it."}));
    assert_eq!(data("tool_call_started"), json!({"name": "bash"}));
    assert_eq!(data("reply")["tool_calls"][0]["name"], "bash");
    assert_eq!(data("usage")["usage"]["input"], 5);
    let resolved = data("approval_resolved");
    assert_eq!(
        (&resolved["allowed"], &resolved["by"]),
        (&json!(true), &json!("client"))
    );
    assert_eq!(data("tool_result")["is_error"], false);
    assert_eq!(
        data("turn_ended"),
        json!({"turn": 1, "outcome": "completed", "error": null})
    );
    // Durable events carry consecutive seqs, the others none
    assert_eq!(seqs(&lines), (0..9).collect::<Vec<_>>());

    // Sent again (a client that reconnected and never saw the reply): the same turn, not a second one
    let (events, reply) = raw
        .call_seen(
            "turn.send",
            json!({"text": "clean up", "client_msg_id": "m1"}),
        )
        .await;
    assert_eq!(
        (names(&events).len(), &reply["result"]),
        (0, &json!({"turn": 1}))
    );
    // Answered already
    let stale = json!({"approval_id": asked["approval_id"], "allow": false});
    let reply = raw.call("approval.answer", stale).await;
    assert_eq!(reply["error"]["code"], "stale");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_other_requests_answer_as_documented() {
    let session = session(&[json!({"events": [{"text": "Hm"}, {"pause_ms": 60_000}]})]);
    let (mut raw, welcome, _) = attach(&session, json!({})).await;
    let model = format!(
        "{}/{}",
        welcome["thread"]["model"]["provider"].as_str().unwrap(),
        welcome["thread"]["model"]["id"].as_str().unwrap()
    );
    let reply = raw.call("ping", json!({})).await;
    assert_eq!(reply["result"], json!({}));
    let reply = raw.call("models.list", json!({})).await;
    let rows = reply["result"]["models"].as_array().unwrap();
    assert!(!rows.is_empty() && rows.iter().all(|row| row["key"].is_string()));
    for topic in ["config", "skills", "mcp"] {
        let reply = raw.call("info.get", json!({"topic": topic})).await;
        assert!(reply["result"]["markdown"].is_string(), "{topic}: {reply}");
    }
    let (events, reply) = raw
        .call_seen(
            "thread.set_model",
            json!({"model": model, "effort": "high"}),
        )
        .await;
    assert_eq!(names(&events), ["model_changed"]);
    assert_eq!(reply["result"]["model"]["effort"], "high");
    let reply = raw
        .call("thread.set_model", json!({"model": "no/such"}))
        .await;
    assert_eq!(reply["error"]["code"], "unknown_model");
    let reply = raw.call("daemon.status", json!({})).await;
    let status = &reply["result"];
    assert_eq!(
        (&status["state"], &status["clients"]),
        (&json!("idle"), &json!(1))
    );
    assert_eq!(status["pid"], std::process::id());
    assert!(status["uptime_ms"].is_u64() && status["mcp"].is_array());

    // Only a daemon can be upgraded
    let reply = raw.call("daemon.upgrade", json!({"exe": "/x"})).await;
    assert_eq!(reply["error"]["code"], "unknown_method");

    // From the future, malformed, and not a request at all
    let reply = raw.call("turn.rewind", json!({})).await;
    assert_eq!(reply["error"]["code"], "unknown_method");
    let reply = raw.call("info.get", json!({"topic": "weather"})).await;
    assert_eq!(reply["error"]["code"], "invalid_params");
    raw.line(json!({"wave": "hello"})).await;

    // While a turn runs
    raw.call("turn.send", json!({"text": "think"})).await;
    raw.event("text_delta").await;
    for (method, params) in [
        ("turn.send", json!({"text": "more"})),
        ("thread.set_model", json!({"model": model})),
        ("daemon.shutdown", json!({})),
    ] {
        let reply = raw.call(method, params).await;
        assert_eq!(reply["error"]["code"], "busy", "{method}");
    }
    let (events, reply) = raw.call_seen("turn.cancel", json!({})).await;
    assert_eq!(reply["result"], json!({}));
    let ended = events.last().unwrap();
    assert_eq!(
        (&ended["event"], &ended["data"]["outcome"]),
        (&json!("turn_ended"), &json!("cancelled"))
    );
    // Idle: nothing to cancel, no event
    let (events, reply) = raw.call_seen("turn.cancel", json!({})).await;
    assert_eq!((names(&events).len(), &reply["result"]), (0, &json!({})));

    let (events, reply) = raw.call_seen("daemon.shutdown", json!({})).await;
    assert_eq!(reply["result"], json!({}));
    let mut lines = events;
    if !names(&lines).contains(&"closing") {
        lines.extend(raw.event("closing").await);
    }
    assert_eq!(
        lines.last().unwrap()["data"],
        json!({"reason": "shutdown", "reconnect": false})
    );
    assert_eq!(raw.next().await, None);
    // The connection may be gone a moment earlier
    tokio::time::timeout(SOON, session.ended()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forced_shutdown_cancels_the_turn_and_mcp_notices_are_passed_on() {
    let mut config = config(&[json!({"events": [{"text": "Hm"}, {"pause_ms": 60_000}]})]);
    let (mcp, notices) = std::sync::mpsc::channel();
    config.notices = Some(crate::session::Notices::start(notices));
    let session = Session::spawn(config, &tokio::runtime::Handle::current());
    let (mut raw, ..) = attach(&session, json!({})).await;
    mcp.send(crate::mcp::Notice::Failed {
        server: "docs".into(),
        reason: "no answer".into(),
    })
    .unwrap();
    let notice = raw.event("notice").await.pop().unwrap()["data"].clone();
    assert_eq!(
        (&notice["level"], &notice["show"]),
        (&json!("error"), &json!("toast"))
    );
    assert!(notice["text"].as_str().unwrap().contains("docs"));
    raw.call("turn.send", json!({"text": "think"})).await;
    raw.event("text_delta").await;
    let (mut lines, reply) = raw
        .call_seen("daemon.shutdown", json!({"force": true}))
        .await;
    assert_eq!(reply["result"], json!({}));
    if !names(&lines).contains(&"closing") {
        lines.extend(raw.event("closing").await);
    }
    assert_eq!(names(&lines), ["turn_ended", "closing"]);
    assert_eq!(lines[0]["data"]["outcome"], "cancelled");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_turn_says_why_and_policies_travel_with_the_message() {
    let dir = tempfile::tempdir().unwrap();
    let risky = format!("rm -rf {}", dir.path().join("nothing-here").display());
    let session = session(&[
        json!({"error": {"status": 400, "message": "refused"}}),
        // This session's own policy is to ask
        json!({"events": [bash("r1", &risky)]}),
        // As `capy -p` sends it: a call that needs approval is denied, and the model carries on
        json!({"events": [bash("r2", &risky)]}),
        json!({"expect": {"tool_result_contains": "running non-interactively"},
               "events": [bash("r3", "echo hi")]}),
    ]);
    let (mut raw, ..) = attach(&session, json!({})).await;
    raw.call("turn.send", json!({"text": "one"})).await;
    let ended = raw.event("turn_ended").await.pop().unwrap();
    assert_eq!(ended["data"]["outcome"], "failed");
    assert!(ended["data"]["error"].as_str().unwrap().contains("refused"));

    raw.call("turn.send", json!({"text": "two"})).await;
    raw.event("approval_requested").await;
    assert_eq!(session.status().borrow().state, State::Approval);
    // The turn has ended when the reply is there
    let (events, _) = raw.call_seen("turn.cancel", json!({})).await;
    assert_eq!(names(&events).last(), Some(&"turn_ended"));

    let send = json!({"text": "three", "approval": "deny-continue", "max_requests": 2});
    raw.call("turn.send", send).await;
    let lines = raw.event("turn_ended").await;
    let resolved = lines
        .iter()
        .find(|line| line["event"] == "approval_resolved")
        .unwrap();
    assert_eq!(
        (&resolved["data"]["allowed"], &resolved["data"]["by"]),
        (&json!(false), &json!("policy"))
    );
    let error = lines.last().unwrap()["data"]["error"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(error.contains("--max-turns 2"), "{error}");
}

// ---------------------------------------------------------------------------------------------------------------
// Several clients, replay and resume

#[tokio::test(flavor = "multi_thread")]
async fn every_client_sees_the_same_and_the_first_answer_wins() {
    let dir = tempfile::tempdir().unwrap();
    let risky = format!("rm -rf {}", dir.path().join("nothing-here").display());
    let session = session(&[
        json!({"events": [{"text": "On it."}, bash("c1", &risky)]}),
        json!({"events": [{"text": "Done."}]}),
    ]);
    let (mut a, ..) = attach(&session, json!({})).await;
    let (mut b, ..) = attach(&session, json!({})).await;
    a.call("turn.send", json!({"text": "clean up"})).await;
    let mut seen_a = a.event("approval_requested").await;
    let mut seen_b = b.event("approval_requested").await;
    let approval = seen_b.last().unwrap()["data"]["approval_id"].clone();
    let reply = b
        .call(
            "approval.answer",
            json!({"approval_id": approval, "allow": true}),
        )
        .await;
    assert_eq!(reply["result"], json!({}));
    let reply = a
        .call(
            "approval.answer",
            json!({"approval_id": approval, "allow": false}),
        )
        .await;
    assert_eq!(reply["error"]["code"], "stale");
    for (raw, seen) in [(&mut a, &mut seen_a), (&mut b, &mut seen_b)] {
        if !names(seen).contains(&"turn_ended") {
            seen.extend(raw.event("turn_ended").await);
        }
    }
    assert_eq!(seen_a, seen_b);
    assert!(seen_a.iter().any(|line| line["data"]["by"] == "client"));

    // A client that comes later is replayed exactly the durable events, and one that knows some gets the rest
    let (_c, welcome, mut replay) = attach(&session, json!({})).await;
    assert_eq!(replay.pop().unwrap()["data"]["turn"], Value::Null);
    assert_eq!(replay, durable(&seen_a));
    let last = seqs(&replay).last().copied();
    assert_eq!(welcome["thread"]["last_seq"].as_u64(), last);
    let (_d, _, mut rest) = attach(&session, json!({"resume_after": 3})).await;
    rest.pop();
    assert_eq!(rest, durable(&seen_a)[4..]);
    let (_e, _, all_known) = attach(&session, json!({"resume_after": last})).await;
    assert_eq!(names(&all_known), ["synced"]);
    let (_f, _, none) = attach(&session, json!({"replay": false})).await;
    assert_eq!(names(&none), ["synced"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn attaching_mid_turn_catches_up_without_gaps_or_doubles() {
    let dir = tempfile::tempdir().unwrap();
    let seen = dir.path().join("seen");
    let gate = dir.path().join("go");
    let wait = format!(
        "while [ ! -e {} ]; do sleep 0.02; done; echo went",
        gate.display()
    );
    let risky = format!("rm -rf {}", dir.path().join("nothing-here").display());
    let session = session(&[
        json!({"events": [{"text": "First "}, {"text": "half"}, {"tool_call": {"id": "c1", "name": "bash"}},
            {"wait_for_file": seen}, {"tool_args": json!({"command": wait}).to_string()}]}),
        json!({"events": [bash("c2", &risky)]}),
    ]);
    let (mut first, ..) = attach(&session, json!({})).await;
    first.call("turn.send", json!({"text": "go"})).await;
    first.event("tool_call_started").await;

    // While the reply streams: the text and calls so far
    let (mut mid, welcome, replay) = attach(&session, json!({})).await;
    assert_eq!(welcome["thread"]["state"], "running");
    assert_eq!(
        names(&replay),
        ["thread_started", "turn_started", "user_message", "synced"]
    );
    let turn = &replay.last().unwrap()["data"]["turn"];
    assert_eq!((&turn["turn"], &turn["request"]), (&json!(1), &json!(1)));
    assert_eq!(turn["partial_text"], "First half");
    assert_eq!(turn["started_tools"], json!(["bash"]));
    assert_eq!(turn["pending_approval"], Value::Null);
    assert!(turn["elapsed_ms"].is_u64());
    // Then what comes next, and nothing again
    std::fs::write(&seen, "").unwrap();
    let live = mid.event("reply").await;
    assert_eq!(names(&live), ["reply"]);
    assert_eq!(live[0]["data"]["text"], "First half");

    // While the tool runs: no request in progress
    let (_tool, _, replay) = attach(&session, json!({})).await;
    let turn = &replay.last().unwrap()["data"]["turn"];
    assert_eq!(
        (&turn["request"], &turn["partial_text"]),
        (&Value::Null, &json!(""))
    );
    std::fs::write(&gate, "").unwrap();

    // While an approval waits: it can be answered from the snapshot of the turn
    let asked = mid.event("approval_requested").await.pop().unwrap()["data"].clone();
    let (mut late, welcome, replay) = attach(&session, json!({})).await;
    assert_eq!(welcome["thread"]["state"], "approval");
    let pending = &replay.last().unwrap()["data"]["turn"]["pending_approval"];
    assert_eq!(*pending, asked);
    let answer = json!({"approval_id": pending["approval_id"], "allow": false});
    let reply = late.call("approval.answer", answer).await;
    assert_eq!(reply["result"], json!({}));
    first.event("turn_ended").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_stops_reading_is_dropped_and_resumes() {
    // More text than the pipe and the queue hold
    let mut events: Vec<Value> = (0..400).map(|i| json!({"text": format!("{i} ")})).collect();
    events.push(json!({"text": "end"}));
    let session = session(&[
        json!({"events": events}),
        json!({"events": [{"text": "Again."}]}),
    ]);
    let slow = Options {
        queue: 16,
        write_timeout: Some(Duration::from_secs(30)),
        ..Options::embedded()
    };
    let mut raw = Raw::open(&session, slow, 2048);
    raw.hello(json!({})).await;
    raw.event("synced").await;
    let (mut watcher, ..) = attach(&session, json!({})).await;
    watcher.call("turn.send", json!({"text": "count"})).await;
    let all = watcher.event("turn_ended").await;
    // The session didn't wait for the slow one, which now reads what was queued for it and then the reason
    let got = raw.event("closing").await;
    assert_eq!(
        got.last().unwrap()["data"],
        json!({"reason": "lagged", "reconnect": true})
    );
    assert_eq!(raw.next().await, None);
    assert_eq!(
        got[..got.len() - 1],
        all[..got.len() - 1],
        "a prefix, without gaps"
    );
    let last = *seqs(&got).last().unwrap();
    let (_raw, _, mut rest) = attach(&session, json!({"resume_after": last})).await;
    rest.pop();
    let mut whole = durable(&got);
    whole.extend(rest);
    assert_eq!(whole, durable(&all));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_takes_no_writes_is_dropped_after_the_timeout() {
    let text = "x".repeat(4096);
    let session =
        session(&[json!({"events": [{"text": text}, {"text": text}, {"pause_ms": 60_000}]})]);
    let stuck = Options {
        write_timeout: Some(Duration::from_millis(100)),
        ..Options::embedded()
    };
    let mut raw = Raw::open(&session, stuck, 2048);
    raw.hello(json!({})).await;
    raw.event("synced").await;
    assert_eq!(session.status().borrow().clients, 1);
    // Sent without reading a reply
    raw.line(json!({"id": 1, "method": "turn.send", "params": {"text": "go"}}))
        .await;
    let mut status = session.status();
    let dropped = status.wait_for(|status| status.clients == 0);
    let status = tokio::time::timeout(SOON, dropped)
        .await
        .unwrap()
        .unwrap()
        .clone();
    // The turn goes on without it
    assert_eq!(status.state, State::Running);
}

// ---------------------------------------------------------------------------------------------------------------
// Ends

#[tokio::test(flavor = "multi_thread")]
async fn an_approval_nobody_can_answer_expires() {
    let dir = tempfile::tempdir().unwrap();
    let risky = format!("rm -rf {}", dir.path().join("nothing-here").display());
    let session = session(&[json!({"events": [bash("c1", &risky)]})]);
    // It can't approve: no capability
    let (mut print, ..) = attach(&session, json!({"capabilities": []})).await;
    let (mut tui, ..) = attach(&session, json!({})).await;
    print.call("turn.send", json!({"text": "clean up"})).await;
    let asked = print.event("approval_requested").await.pop().unwrap();
    let id = asked["data"]["approval_id"].as_u64().unwrap();
    let day = Duration::from_secs(24 * 3600);
    // Someone is there who can answer: it stays
    session.expire_approval(id, day);
    print.call("ping", json!({})).await;
    assert_eq!(session.status().borrow().approval, Some(id));
    tui.writer.shutdown().await.unwrap();
    let mut status = session.status();
    let left = status.wait_for(|status| status.approvers == 0);
    tokio::time::timeout(SOON, left).await.unwrap().unwrap();
    session.expire_approval(id, day);
    let lines = print.event("turn_ended").await;
    assert_eq!(lines[0]["event"], "approval_resolved");
    assert_eq!(lines[0]["data"]["by"], "policy");
    assert_eq!(lines[1]["event"], "tool_result");
    let detail = lines[1].to_string();
    assert!(
        detail.contains("nobody was there to give it for 24 hours"),
        "{detail}"
    );
    assert_eq!(lines.last().unwrap()["data"]["outcome"], "completed");
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_records_the_turn_as_interrupted_like_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let store = ThreadStore::new(Home::new(dir.path().join("capy")));
    let mut config = config(&[json!({"events": [bash("c1", "sleep 60")]})]);
    config.store = Some(store.clone());
    let session = Session::spawn(config, &tokio::runtime::Handle::current());
    let (mut raw, ..) = attach(&session, json!({})).await;
    raw.call("turn.send", json!({"text": "wait"})).await;
    let mut lines = raw.event("reply").await;
    let before = std::time::Instant::now();
    session.close(End::Interrupted).await;
    assert!(before.elapsed() < SOON);
    lines.extend(raw.event("closing").await);
    let n = lines.len();
    assert_eq!(
        names(&lines)[n - 3..],
        ["tool_result", "turn_ended", "closing"]
    );
    assert_eq!(lines[n - 2]["data"]["outcome"], "interrupted");
    assert_eq!(raw.next().await, None);

    // Reopened, it looks the same, and there is nothing to repair
    let id = store.list().unwrap()[0].meta.id;
    let resume = tokio::task::spawn_blocking(move || crate::session::open(&store, id).unwrap());
    let mut config = self::config(&[]);
    config.resume = Some(resume.await.unwrap());
    let session = Session::spawn(config, &tokio::runtime::Handle::current());
    let (_raw, _, mut replay) = attach(&session, json!({})).await;
    replay.pop();
    assert_eq!(replay, durable(&lines));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unattended_session_ends_only_when_nobody_is_there() {
    let session = session(&[]);
    let (mut raw, ..) = attach(&session, json!({})).await;
    assert!(!session.close_if_unattended().await);
    assert_eq!(raw.call("ping", json!({})).await["result"], json!({}));
    drop(raw);
    let mut status = session.status();
    let gone = status.wait_for(|status| status.clients == 0);
    tokio::time::timeout(SOON, gone).await.unwrap().unwrap();
    assert!(session.close_if_unattended().await);
    assert!(status.borrow_and_update().ended);
    // A client that connects now sees the connection close before a welcome, and tries elsewhere
    let mut raw = Raw::open(&session, Options::embedded(), 1 << 20);
    raw.line(json!({"capy": "hello", "protocol": {"min": 1, "max": 1},
        "client": {"kind": "tui", "version": "0"}}))
        .await;
    assert_eq!(raw.next().await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_without_the_token_learns_and_changes_nothing() {
    let session = session(&[]);
    let options = || Options {
        token: Some("right".to_string()),
        ..Options::embedded()
    };
    for more in [json!({}), json!({"token": "wrong"}), json!({"token": ""})] {
        let mut raw = Raw::open(&session, options(), 1 << 20);
        let answer = raw.hello(more).await;
        assert_eq!(answer["capy"], "incompatible", "{answer}");
        assert_eq!(answer["will_upgrade"], false);
        let message = answer["message"].as_str().unwrap();
        assert!(message.contains("restart it"), "{message}");
        assert_eq!(answer["thread"], Value::Null);
        assert_eq!(raw.next().await, None);
    }
    assert_eq!(session.status().borrow().clients, 0);
    let mut raw = Raw::open(&session, options(), 1 << 20);
    let answer = raw.hello(json!({"token": "right"})).await;
    assert_eq!(answer["capy"], "welcome", "{answer}");
}
