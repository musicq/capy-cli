//! Store and journal together, on a temporary capy home. Nothing here touches the real `~/.capy`: every test
//! builds its `Home` on a temp dir, and the child processes get `CAPY_HOME` pointing at one.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

use super::journal::{AssistantPart, INTERRUPTED_TEXT, StoredAssistant, UserPart};
use super::*;
use crate::llm::{
    self, AssistantContent, AssistantMessage, Image, Message, StopReason, ToolCall, ToolResult,
    UserContent,
};
use crate::paths::Home;
use crate::prompt::SessionPrompt;

struct Fixture {
    _tmp: tempfile::TempDir,
    workspace: PathBuf,
    store: ThreadStore,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("work");
        fs::create_dir(&workspace).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let store = ThreadStore::new(Home::new(tmp.path().join("capy")));
        Self {
            _tmp: tmp,
            workspace,
            store,
        }
    }

    fn home(&self) -> &Home {
        self.store.home()
    }

    fn started(&self, id: ThreadId) -> ThreadStarted {
        let prompt = SessionPrompt::capture_in(self.workspace.clone()).unwrap();
        ThreadStarted::new(id, &prompt, &[])
    }

    /// A new thread with its lock and journal, nothing but record 0 written
    fn create(&self) -> (ThreadLock, Journal) {
        let id = ThreadId::new();
        let lock = self.store.lock(id).unwrap();
        let journal = self.store.create(&lock, self.started(id)).unwrap();
        (lock, journal)
    }

    fn journal_text(&self, id: ThreadId) -> String {
        fs::read_to_string(self.home().journal_file(id)).unwrap()
    }
}

/// A 1×1 PNG, base64
fn tiny_png() -> String {
    let mut bytes = Vec::new();
    let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 255]));
    img.write_to(
        &mut std::io::Cursor::new(&mut bytes),
        image::ImageFormat::Png,
    )
    .unwrap();
    BASE64.encode(bytes)
}

fn call(id: &str, name: &str) -> AssistantContent {
    AssistantContent::ToolCall(ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: json!({"path": "a.txt"}),
    })
}

fn reply(content: Vec<AssistantContent>, stop: StopReason) -> AssistantMessage {
    AssistantMessage { content, stop }
}

fn result(call_id: &str, content: &str) -> ToolResult {
    ToolResult {
        call_id: call_id.into(),
        content: content.into(),
        is_error: false,
        images: Vec::new(),
    }
}

fn message(turn: u64, client_msg_id: Option<&str>, shown: &str) -> journal::UserMessage {
    journal::UserMessage {
        turn,
        client_msg_id: client_msg_id.map(str::to_string),
        shown: shown.into(),
        content: Vec::new(),
        waiting: None,
        tasks: Vec::new(),
        commands: Vec::new(),
        from_capy: false,
        note: false,
    }
}

/// Start turn `turn` with a text message
fn start_turn(journal: &mut Journal, turn: u64, text: &str) {
    journal
        .append(RecordBody::TurnStarted {
            turn,
            model: "anthropic/claude-opus-5-5".into(),
            effort: Some("high".into()),
            kind: None,
        })
        .unwrap();
    journal
        .user_message(message(turn, None, text), &[UserContent::Text(text.into())])
        .unwrap();
}

fn end_turn(journal: &mut Journal, turn: u64) {
    journal
        .append(RecordBody::TurnEnded {
            reason: None,
            turn,
            outcome: TurnOutcome::Completed,
            error: None,
            changes: None,
        })
        .unwrap();
}

/// Every tool call in the history is followed by its result, before the next user or assistant message
fn assert_valid_history(history: &[Arc<Message>]) {
    let mut pending: Vec<String> = Vec::new();
    for message in history {
        match &**message {
            Message::User(_) => assert!(pending.is_empty(), "unanswered calls: {pending:?}"),
            Message::Assistant(reply) => {
                assert!(pending.is_empty(), "unanswered calls: {pending:?}");
                pending = reply.tool_calls().map(|c| c.id.clone()).collect();
            }
            Message::ToolResult(result) => {
                let at = pending
                    .iter()
                    .position(|id| *id == result.call_id)
                    .expect("a result without a call");
                pending.remove(at);
            }
        }
    }
    assert!(pending.is_empty(), "unanswered calls: {pending:?}");
}

#[test]
fn a_full_turn_round_trips_through_the_journal() {
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    let id = lock.id();
    let png = tiny_png();

    journal
        .append(RecordBody::TurnStarted {
            turn: 1,
            model: "anthropic/claude-opus-5-5".into(),
            effort: Some("high".into()),
            kind: None,
        })
        .unwrap();
    let user = vec![
        UserContent::Text("what is in this picture?\nsecond line".into()),
        UserContent::Image {
            mime: "image/png".into(),
            data: png.clone(),
        },
    ];
    journal
        .user_message(message(1, Some("m-1"), "what is in this picture?"), &user)
        .unwrap();
    let first = reply(
        vec![
            AssistantContent::Thinking {
                text: "look".into(),
                signature: Some("c2ln".into()),
            },
            AssistantContent::Text("Checking.".into()),
            call("c1", "read_file"),
            call("c2", "mcp__img__shot"),
        ],
        StopReason::ToolUse,
    );
    journal.assistant_message(1, 0, &first, None).unwrap();
    journal
        .usage(
            1,
            "anthropic/claude-opus-5-5",
            llm::Usage {
                input: 10,
                output: 5,
                cache_read: 100,
                cache_write: 1,
            },
            0,
        )
        .unwrap();
    journal
        .append(RecordBody::Approval {
            turn: 1,
            approval_id: None,
            call_id: "c1".into(),
            reason: Some("outside the workspace".into()),
            allowed: true,
            by: ApprovalBy::Client,
        })
        .unwrap();
    journal
        .tool_result(1, &result("c1", "hello"), None)
        .unwrap();
    let with_image = ToolResult {
        call_id: "c2".into(),
        content: String::new(),
        is_error: false,
        images: vec![Image {
            mime: "image/png".into(),
            data: png.clone(),
        }],
    };
    journal.tool_result(1, &with_image, None).unwrap();
    let second = reply(
        vec![AssistantContent::Text("A pixel.".into())],
        StopReason::EndTurn,
    );
    journal
        .assistant_message(1, 1, &second, Some(41_200))
        .unwrap();
    journal
        .usage(
            1,
            "anthropic/claude-opus-5-5",
            llm::Usage {
                input: 3,
                output: 2,
                cache_read: 0,
                cache_write: 0,
            },
            2,
        )
        .unwrap();
    end_turn(&mut journal, 1);
    journal
        .append(RecordBody::ModelChanged {
            model: "deepseek/deepseek-chat".into(),
            effort: None,
        })
        .unwrap();
    assert_eq!(journal.next_seq(), 12);
    drop(journal);

    // The image went to blobs/, not into the journal
    let text = fx.journal_text(id);
    assert!(!text.contains(&png));
    let blobs: Vec<_> = fs::read_dir(fx.home().blobs_dir(id)).unwrap().collect();
    assert_eq!(blobs.len(), 1, "the same image is stored once");
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 12);
    for (i, line) in lines.iter().enumerate() {
        assert_eq!(line["seq"], i as u64);
        assert!(line["ts"].as_u64().unwrap() > 0);
    }
    assert_eq!(lines[0]["type"], "thread_started");
    assert_eq!(lines[0]["format"], 1);
    assert_eq!(lines[2]["content"][1]["type"], "image");
    assert_eq!(lines[2]["content"][1]["width"], 1);

    let opened = fx.store.open(&lock).unwrap();
    assert!(opened.repair.is_empty());
    assert_eq!(opened.records.len(), 12);
    assert_eq!(opened.started.id, id);
    assert_eq!(opened.started.workspace_root, fx.workspace);
    assert_eq!(opened.journal.next_seq(), 12);
    let expected = vec![
        Message::User(user),
        Message::Assistant(first),
        Message::ToolResult(result("c1", "hello")),
        Message::ToolResult(with_image),
        Message::Assistant(second),
    ];
    assert_eq!(format!("{:?}", opened.history), format!("{expected:?}"));
    assert_eq!(
        opened.totals.model.as_deref(),
        Some("deepseek/deepseek-chat")
    );
    assert_eq!(opened.totals.effort, None);
    assert_eq!(opened.totals.next_turn, 2);
    assert_eq!(opened.totals.web_requests, 2);
    assert_eq!(
        opened.totals.usage["anthropic/claude-opus-5-5"],
        llm::Usage {
            input: 13,
            output: 7,
            cache_read: 100,
            cache_write: 1
        }
    );

    let meta = &opened.journal.meta().clone();
    assert_eq!(meta.title, "what is in this picture?");
    assert_eq!(meta.turns, 1);
    assert_eq!(meta.last_outcome, Some(TurnOutcome::Completed));
    assert_eq!(meta.model.as_deref(), Some("deepseek/deepseek-chat"));
    assert_eq!(meta.last_seq, 11);
    let on_disk: ThreadMeta =
        serde_json::from_slice(&fs::read(fx.home().meta_file(id)).unwrap()).unwrap();
    assert_eq!(&on_disk, meta);
}

#[test]
fn nothing_is_written_before_the_first_message() {
    let fx = Fixture::new();
    let id = ThreadId::new();
    let lock = fx.store.lock(id).unwrap();
    assert!(!fx.home().threads_dir().exists());
    assert!(fx.home().lock_file(id).exists());
    drop(lock);
    // The lock file goes with the lock
    assert!(!fx.home().lock_file(id).exists());
    assert!(fx.store.list().unwrap().is_empty());
}

#[test]
fn meta_is_written_at_the_first_message_turn_end_and_model_change() {
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    let meta_path = fx.home().meta_file(lock.id());
    assert!(!meta_path.exists());
    start_turn(&mut journal, 1, "hello there");
    let meta: ThreadMeta = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    assert_eq!(meta.title, "hello there");
    assert_eq!(meta.last_outcome, None);
    end_turn(&mut journal, 1);
    let meta: ThreadMeta = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    assert_eq!(meta.last_outcome, Some(TurnOutcome::Completed));
    journal
        .append(RecordBody::ModelChanged {
            model: "x/y".into(),
            effort: None,
        })
        .unwrap();
    let meta: ThreadMeta = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    assert_eq!(meta.model.as_deref(), Some("x/y"));
}

#[test]
fn a_torn_last_line_is_cut_off() {
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    let id = lock.id();
    start_turn(&mut journal, 1, "hi");
    end_turn(&mut journal, 1);
    drop(journal);
    let good = fs::read(fx.home().journal_file(id)).unwrap();
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(fx.home().journal_file(id))
        .unwrap();
    let torn = br#"{"seq":4,"ts":1,"type":"turn_star"#;
    file.write_all(torn).unwrap();
    drop(file);

    let opened = fx.store.open(&lock).unwrap();
    assert_eq!(opened.repair.truncated_bytes, torn.len() as u64);
    assert_eq!(opened.repair.saved_to, None);
    assert_eq!(opened.repair.interrupted_turn, None);
    assert_eq!(opened.records.len(), 4);
    assert_eq!(fs::read(fx.home().journal_file(id)).unwrap(), good);
    // Appending goes on cleanly after the cut
    let mut journal = opened.journal;
    start_turn(&mut journal, 2, "again");
    drop(journal);
    let opened = fx.store.open(&lock).unwrap();
    // 4 old, 2 new, and the turn_ended that closes the unfinished turn 2
    assert_eq!(opened.records.len(), 7);
    assert_eq!(opened.records[4].seq, 4);
}

#[test]
fn garbage_before_good_lines_is_cut_and_saved() {
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    let id = lock.id();
    start_turn(&mut journal, 1, "hi");
    end_turn(&mut journal, 1);
    drop(journal);
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(fx.home().journal_file(id))
        .unwrap();
    file.write_all(
        b"\x00\x00garbage\n{\"seq\":4,\"ts\":1,\"type\":\"model_changed\",\"model\":\"a/b\"}\n",
    )
    .unwrap();
    drop(file);

    let opened = fx.store.open(&lock).unwrap();
    let saved = opened
        .repair
        .saved_to
        .clone()
        .expect("complete lines are kept");
    assert!(
        fs::read_to_string(&saved)
            .unwrap()
            .contains("model_changed")
    );
    #[cfg(unix)]
    assert_eq!(crate::paths::tests::mode(&saved), 0o600);
    assert_eq!(opened.records.len(), 4);
}

#[test]
fn an_unfinished_turn_gets_interrupted_results_and_an_end() {
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    start_turn(&mut journal, 1, "first");
    end_turn(&mut journal, 1);
    start_turn(&mut journal, 2, "edit two files");
    journal
        .assistant_message(
            2,
            0,
            &reply(
                vec![call("a", "edit_file"), call("b", "bash"), call("c", "ls")],
                StopReason::ToolUse,
            ),
            None,
        )
        .unwrap();
    journal.tool_result(2, &result("a", "ok"), None).unwrap();
    // capy dies here: b is running, c has not started
    drop(journal);

    let opened = fx.store.open(&lock).unwrap();
    assert_eq!(opened.repair.interrupted_turn, Some(2));
    assert_eq!(opened.repair.interrupted_calls, vec!["b", "c"]);
    let tail: Vec<&RecordBody> = opened.records[opened.records.len() - 3..]
        .iter()
        .map(|r| &r.body)
        .collect();
    for (body, id) in tail[..2].iter().zip(["b", "c"]) {
        let RecordBody::ToolResult(r) = body else {
            panic!("{body:?}")
        };
        assert_eq!(r.call_id, id);
        assert!(r.is_error);
        assert_eq!(r.synthetic, Some(Synthetic::Interrupted));
        assert_eq!(r.content, INTERRUPTED_TEXT);
    }
    assert_eq!(
        tail[2],
        &RecordBody::TurnEnded {
            reason: None,
            turn: 2,
            outcome: TurnOutcome::Interrupted,
            error: None,
            changes: None,
        }
    );
    assert_valid_history(&opened.history);
    assert_eq!(
        opened.journal.meta().last_outcome,
        Some(TurnOutcome::Interrupted)
    );
    assert_eq!(opened.totals.next_turn, 3);
    let count = opened.records.len();
    drop(opened);

    // Repair is done once
    let again = fx.store.open(&lock).unwrap();
    assert!(again.repair.is_empty());
    assert_eq!(again.records.len(), count);
}

#[test]
fn an_unfinished_turn_without_tool_calls_is_just_ended() {
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    start_turn(&mut journal, 1, "streaming when it died");
    drop(journal);
    let opened = fx.store.open(&lock).unwrap();
    assert_eq!(opened.repair.interrupted_turn, Some(1));
    assert!(opened.repair.interrupted_calls.is_empty());
    assert_eq!(opened.records.len(), 4);
    assert_eq!(opened.history.len(), 1);
}

#[test]
fn a_torn_line_inside_an_unfinished_turn_is_cut_then_the_turn_is_closed() {
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    start_turn(&mut journal, 1, "go");
    journal
        .assistant_message(
            1,
            0,
            &reply(vec![call("x", "bash")], StopReason::ToolUse),
            None,
        )
        .unwrap();
    drop(journal);
    let path = fx.home().journal_file(lock.id());
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(br#"{"seq":4,"ts":1,"type":"tool_result","turn":1,"call_id":"x","cont"#)
        .unwrap();
    drop(file);
    let opened = fx.store.open(&lock).unwrap();
    assert!(opened.repair.truncated_bytes > 0);
    assert_eq!(opened.repair.interrupted_calls, vec!["x"]);
    assert_valid_history(&opened.history);
    // Every line on disk parses again
    for line in fx.journal_text(lock.id()).lines() {
        Record::parse(line.as_bytes()).unwrap().unwrap();
    }
}

#[test]
fn history_stays_valid_when_an_ended_turn_left_a_call_open() {
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    start_turn(&mut journal, 1, "one");
    journal
        .assistant_message(
            1,
            0,
            &reply(vec![call("lost", "bash")], StopReason::ToolUse),
            None,
        )
        .unwrap();
    journal
        .append(RecordBody::TurnEnded {
            reason: None,
            turn: 1,
            outcome: TurnOutcome::Failed,
            error: Some("network".into()),
            changes: None,
        })
        .unwrap();
    start_turn(&mut journal, 2, "two");
    // A stray result for a call nobody made
    journal.tool_result(2, &result("ghost", "?"), None).unwrap();
    end_turn(&mut journal, 2);
    drop(journal);
    let opened = fx.store.open(&lock).unwrap();
    assert_valid_history(&opened.history);
    assert_eq!(opened.history.len(), 4);
    let Message::ToolResult(r) = &*opened.history[2] else {
        panic!()
    };
    assert_eq!(r.call_id, "lost");
    assert_eq!(r.content, INTERRUPTED_TEXT);
}

#[test]
fn a_newer_format_is_refused_and_a_damaged_record_is_not_guessed_at() {
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    start_turn(&mut journal, 1, "hi");
    drop(journal);
    let path = fx.home().journal_file(lock.id());
    let text = fs::read_to_string(&path).unwrap();

    let newer = text.replacen("\"format\":1", "\"format\":2", 1);
    fs::write(&path, &newer).unwrap();
    let err = fx.store.open(&lock).unwrap_err();
    assert!(
        matches!(err, Error::NewerFormat { found: 2, known: 1 }),
        "{err}"
    );
    assert!(err.to_string().contains("newer capy"));
    assert_eq!(fs::read_to_string(&path).unwrap(), newer, "left untouched");

    // A complete line of a known type with a missing field: an error, and the file is not cut
    let damaged = text.replacen(
        "\"type\":\"turn_started\",\"turn\":1",
        "\"type\":\"turn_started\"",
        1,
    );
    assert_ne!(damaged, text);
    fs::write(&path, &damaged).unwrap();
    let err = fx.store.open(&lock).unwrap_err();
    assert!(matches!(err, Error::Corrupt { .. }), "{err}");
    assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
}

#[test]
fn unknown_records_from_a_newer_capy_are_skipped_and_keep_their_seq() {
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    start_turn(&mut journal, 1, "hi");
    end_turn(&mut journal, 1);
    drop(journal);
    let path = fx.home().journal_file(lock.id());
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(
        file,
        r#"{{"seq":4,"ts":5,"type":"daydream","summary":"…"}}"#
    )
    .unwrap();
    drop(file);
    let opened = fx.store.open(&lock).unwrap();
    assert_eq!(opened.records[4].body, RecordBody::Unknown);
    assert_eq!(opened.journal.next_seq(), 5);
}

#[test]
fn records_over_the_line_limit_are_refused_without_using_a_seq() {
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    start_turn(&mut journal, 1, "hi");
    let before = fs::metadata(fx.home().journal_file(lock.id()))
        .unwrap()
        .len();
    let huge = "x".repeat(journal::MAX_LINE);
    let err = journal
        .tool_result(1, &result("c", &huge), None)
        .unwrap_err();
    assert!(matches!(err, Error::TooLarge { .. }), "{err}");
    assert_eq!(journal.next_seq(), 3);
    assert_eq!(
        fs::metadata(fx.home().journal_file(lock.id()))
            .unwrap()
            .len(),
        before
    );
    let err = journal.append(RecordBody::Unknown).unwrap_err();
    assert!(matches!(err, Error::Misuse(_)));
}

#[test]
fn create_checks_the_lock_and_refuses_an_existing_journal() {
    let fx = Fixture::new();
    let (lock, journal) = fx.create();
    drop(journal);
    let err = fx.store.create(&lock, fx.started(lock.id())).unwrap_err();
    assert!(matches!(err, Error::Misuse(_)), "{err}");
    let other = ThreadId::new();
    let err = fx.store.create(&lock, fx.started(other)).unwrap_err();
    assert!(matches!(err, Error::Misuse(_)), "{err}");
}

#[test]
fn persist_false_writes_nothing() {
    let fx = Fixture::new();
    let store = fx.store.clone().with_persist(false);
    let id = ThreadId::new();
    let lock = store.lock(id).unwrap();
    let mut journal = store.create(&lock, fx.started(id)).unwrap();
    assert!(!journal.is_persistent());
    start_turn(&mut journal, 1, "secret plans");
    journal
        .tool_result(
            1,
            &ToolResult {
                images: vec![Image {
                    mime: "image/png".into(),
                    data: tiny_png(),
                }],
                ..result("c", "x")
            },
            None,
        )
        .unwrap();
    end_turn(&mut journal, 1);
    assert_eq!(journal.next_seq(), 5);
    assert_eq!(journal.meta().title, "secret plans");
    drop(journal);
    assert!(!fx.home().threads_dir().exists());
    assert!(store.list().unwrap().is_empty());
}

#[test]
fn a_second_handle_in_the_same_process_cannot_take_the_lock() {
    let fx = Fixture::new();
    let id = ThreadId::new();
    let lock = fx.store.lock(id).unwrap();
    assert!(fx.store.is_live(id));
    assert!(matches!(fx.store.lock(id), Err(Error::Locked(got)) if got == id));
    drop(lock);
    assert!(!fx.store.is_live(id));
    let again = fx.store.lock(id).unwrap();
    // A probe does not disturb the holder, and a stale lock file (a crash) is not live
    assert!(fx.store.is_live(id));
    drop(again);
    fs::write(fx.home().lock_file(id), b"").unwrap();
    assert!(!fx.store.is_live(id));
    fx.store.lock(id).unwrap();
}

/// Run one test of this binary in a child process. Returns its success and its output.
fn run_child(test: &str, env: &[(&str, OsString)]) -> (bool, String) {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env_remove("CAPY_TEST_CHILD")
        .envs(env.iter().map(|(k, v)| (k, v)))
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text)
}

/// Child side of the two-process lock test: try to lock the thread named in CAPY_TEST_CHILD, report the result
#[test]
fn child_lock_probe() {
    let Some(arg) = std::env::var_os("CAPY_TEST_CHILD") else {
        return;
    };
    let id: ThreadId = arg.to_str().unwrap().parse().unwrap();
    let store = ThreadStore::new(Home::from_env().unwrap());
    match store.lock(id) {
        Ok(_) => println!("CHILD-LOCKED"),
        Err(Error::Locked(_)) => println!("CHILD-BUSY live={}", store.is_live(id)),
        Err(e) => panic!("{e}"),
    }
}

#[test]
fn two_processes_cannot_hold_one_thread() {
    let fx = Fixture::new();
    let id = ThreadId::new();
    let env = [
        ("CAPY_HOME", fx.home().root().as_os_str().to_owned()),
        ("CAPY_TEST_CHILD", OsString::from(id.to_string())),
    ];
    let lock = fx.store.lock(id).unwrap();
    let (ok, out) = run_child("thread::tests::child_lock_probe", &env);
    assert!(ok, "{out}");
    assert!(out.contains("CHILD-BUSY live=true"), "{out}");
    drop(lock);
    let (ok, out) = run_child("thread::tests::child_lock_probe", &env);
    assert!(ok, "{out}");
    assert!(out.contains("CHILD-LOCKED"), "{out}");
    // The child's lock went with it
    assert!(!fx.home().lock_file(id).exists());
    fx.store.lock(id).unwrap();
}

#[cfg(unix)]
#[test]
fn thread_files_are_private() {
    use crate::paths::tests::mode;
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    let id = lock.id();
    journal
        .append(RecordBody::TurnStarted {
            turn: 1,
            model: "a/b".into(),
            effort: None,
            kind: None,
        })
        .unwrap();
    journal
        .user_message(
            message(1, None, "look"),
            &[UserContent::Image {
                mime: "image/png".into(),
                data: tiny_png(),
            }],
        )
        .unwrap();
    end_turn(&mut journal, 1);
    let home = fx.home();
    for dir in [
        home.root().to_path_buf(),
        home.threads_dir(),
        home.thread_dir(id),
        home.blobs_dir(id),
        home.run_dir(),
    ] {
        assert_eq!(mode(&dir), 0o700, "{}", dir.display());
    }
    let blob = fs::read_dir(home.blobs_dir(id))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    for file in [
        home.journal_file(id),
        home.meta_file(id),
        home.lock_file(id),
        blob,
    ] {
        assert_eq!(mode(&file), 0o600, "{}", file.display());
    }
}

#[test]
fn blob_names_must_be_hashes() {
    let fx = Fixture::new();
    let (lock, journal) = fx.create();
    let name = journal.blobs().put(b"bytes").unwrap();
    assert_eq!(name.len(), 64);
    assert_eq!(journal.blobs().get(&name).unwrap(), b"bytes");
    fs::write(fx.home().thread_dir(lock.id()).join("x"), b"no").unwrap();
    assert_eq!(journal.blobs().get("../x"), None);
    assert_eq!(journal.blobs().get(&"A".repeat(64)), None);
}

#[test]
fn a_missing_blob_becomes_a_note_not_a_failure() {
    let fx = Fixture::new();
    let (lock, mut journal) = fx.create();
    journal
        .append(RecordBody::TurnStarted {
            turn: 1,
            model: "a/b".into(),
            effort: None,
            kind: None,
        })
        .unwrap();
    journal
        .user_message(
            message(1, None, "pic"),
            &[
                UserContent::Text("pic".into()),
                UserContent::Image {
                    mime: "image/png".into(),
                    data: tiny_png(),
                },
            ],
        )
        .unwrap();
    end_turn(&mut journal, 1);
    drop(journal);
    fs::remove_dir_all(fx.home().blobs_dir(lock.id())).unwrap();
    let opened = fx.store.open(&lock).unwrap();
    let Message::User(content) = &*opened.history[0] else {
        panic!()
    };
    assert!(matches!(&content[1], UserContent::Text(t) if t.starts_with("[image not available")));
}

#[test]
fn listing_reads_meta_newest_first_by_project_and_marks_live_threads() {
    let fx = Fixture::new();
    let (lock_a, mut a) = fx.create();
    start_turn(&mut a, 1, "first thread");
    end_turn(&mut a, 1);
    drop(a);
    std::thread::sleep(Duration::from_millis(5));
    let (lock_b, mut b) = fx.create();
    start_turn(&mut b, 1, "second thread");
    drop(b);
    drop(lock_b);

    // A thread of another project, and junk the listing must skip
    let other = Fixture::new();
    let id_c = ThreadId::new();
    {
        let store = ThreadStore::new(fx.home().clone());
        let lock = store.lock(id_c).unwrap();
        let mut c = store.create(&lock, other.started(id_c)).unwrap();
        start_turn(&mut c, 1, "elsewhere");
        // Make it the oldest
        let mut meta = c.meta().clone();
        meta.updated_ms = 1;
        meta.write(&fx.home().meta_file(id_c)).unwrap();
        // c's drop below does not rewrite meta
    }
    fs::create_dir_all(fx.home().threads_dir().join("not-a-thread")).unwrap();

    let rows = fx.store.list().unwrap();
    let titles: Vec<&str> = rows.iter().map(|r| r.meta.title.as_str()).collect();
    assert_eq!(titles, ["second thread", "first thread", "elsewhere"]);
    assert!(!rows[0].live);
    assert!(rows[1].live, "a's lock is still held");
    assert!(!rows[2].live);

    let project = fx.store.list_project(&fx.workspace).unwrap();
    assert_eq!(project.len(), 2);

    // meta.json missing or damaged: rebuilt from the journal
    fs::remove_file(fx.home().meta_file(lock_a.id())).unwrap();
    fs::write(fx.home().meta_file(id_c), b"{nope").unwrap();
    let rows = fx.store.list().unwrap();
    assert_eq!(rows.len(), 3);
    let a = rows.iter().find(|r| r.meta.id == lock_a.id()).unwrap();
    assert_eq!(a.meta.title, "first thread");
    assert_eq!(a.meta.last_outcome, Some(TurnOutcome::Completed));
    // Listing wrote nothing (it is not the owner)
    assert!(!fx.home().meta_file(lock_a.id()).exists());
}

#[test]
fn prefixes_resolve_to_one_thread() {
    let fx = Fixture::new();
    let a: ThreadId = "0193a5b2-0000-7000-8000-000000000001".parse().unwrap();
    let b: ThreadId = "0193a5b2-0000-7000-8000-000000000002".parse().unwrap();
    let c: ThreadId = "0193ffff-0000-7000-8000-000000000003".parse().unwrap();
    for id in [a, b, c] {
        fs::create_dir_all(fx.home().thread_dir(id)).unwrap();
    }
    assert_eq!(fx.store.resolve("0193FFFF").unwrap(), c);
    assert_eq!(fx.store.resolve(&a.to_string()).unwrap(), a);
    assert_eq!(
        fx.store
            .resolve("0193a5b2-0000-7000-8000-0000000000")
            .map_err(|e| e.to_string()),
        Err("0193a5b2-0000-7000-8000-0000000000 fits several threads: \
             0193a5b2-0000-7000-8000-000000000001, 0193a5b2-0000-7000-8000-000000000002"
            .into())
    );
    assert!(
        matches!(fx.store.resolve("0193a5b200007000800000000000000"), Err(Error::Ambiguous(_, ids)) if ids == [a, b])
    );
    assert!(matches!(fx.store.resolve("abc"), Err(Error::NotFound(_))));
    assert!(matches!(fx.store.resolve(""), Err(Error::NotFound(_))));
}

#[test]
fn remove_refuses_a_live_thread() {
    let fx = Fixture::new();
    let (lock, journal) = fx.create();
    let id = lock.id();
    drop(journal);
    assert!(matches!(fx.store.remove(id), Err(Error::Locked(_))));
    assert!(fx.store.exists(id));
    drop(lock);
    fx.store.remove(id).unwrap();
    assert!(!fx.home().thread_dir(id).exists());
    assert!(!fx.home().lock_file(id).exists());
    assert!(matches!(fx.store.remove(id), Err(Error::NotFound(_))));
}

#[test]
fn prune_removes_old_threads_but_skips_live_ones() {
    let fx = Fixture::new();
    let mk = |title: &str| {
        let (lock, mut journal) = fx.create();
        start_turn(&mut journal, 1, title);
        end_turn(&mut journal, 1);
        lock
    };
    let old = mk("old");
    let old_live = mk("old but live");
    let recent = mk("recent");
    let old_id = old.id();
    drop(old);
    let recent_id = recent.id();
    drop(recent);
    fs::create_dir_all(fx.home().threads_dir().join("keep-me")).unwrap();

    // 91 days from now, everything is old; move "recent" to one day before then
    let later = SystemTime::now() + Duration::from_secs(91 * 24 * 3600);
    let meta_path = fx.home().meta_file(recent_id);
    let mut meta: ThreadMeta = serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
    meta.updated_ms = (later - Duration::from_secs(24 * 3600))
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    meta.write(&meta_path).unwrap();

    assert_eq!(
        fx.store.prune(0, later).unwrap(),
        super::store::PruneReport::default()
    );
    let report = fx.store.prune(store::DEFAULT_KEEP_DAYS, later).unwrap();
    assert_eq!(report.removed, vec![old_id]);
    assert_eq!(report.skipped_live, vec![old_live.id()]);
    assert!(!fx.home().thread_dir(old_id).exists());
    assert!(fx.home().thread_dir(old_live.id()).exists());
    assert!(fx.home().thread_dir(recent_id).exists());
    assert!(fx.home().threads_dir().join("keep-me").exists());
    // Nothing pruned today
    assert!(
        fx.store
            .prune(90, SystemTime::now())
            .unwrap()
            .removed
            .is_empty()
    );
}

#[test]
fn what_undo_needs_goes_after_a_week_also_when_threads_are_kept() {
    let fx = Fixture::new();
    let mk = || {
        let (lock, mut journal) = fx.create();
        start_turn(&mut journal, 1, "one");
        end_turn(&mut journal, 1);
        fs::create_dir_all(fx.home().undo_dir(lock.id()).join("git")).unwrap();
        lock
    };
    let (closed, live) = (mk(), mk());
    let id = closed.id();
    drop(closed);
    let after = |days: u64| SystemTime::now() + Duration::from_secs(days * 24 * 3600);
    fx.store.prune(0, after(6)).unwrap();
    assert!(fx.home().undo_dir(id).exists());
    fx.store.prune(0, after(8)).unwrap();
    assert!(!fx.home().undo_dir(id).exists());
    assert!(fx.home().journal_file(id).exists());
    assert!(fx.home().undo_dir(live.id()).exists());
}

const FAKE_KEY: &str = "sk-ant-api03-CAPYTESTSECRET0123456789abcdefSECRET";

/// Child side of the secrets test: a whole thread written by a process whose environment holds API keys
#[test]
fn child_writes_a_thread_with_keys_in_the_environment() {
    let Some(workspace) = std::env::var_os("CAPY_TEST_CHILD") else {
        return;
    };
    assert_eq!(std::env::var("ANTHROPIC_API_KEY").unwrap(), FAKE_KEY);
    let store = ThreadStore::new(Home::from_env().unwrap());
    let id = ThreadId::new();
    let lock = store.lock(id).unwrap();
    let prompt = SessionPrompt::capture_in(PathBuf::from(workspace)).unwrap();
    let mut journal = store
        .create(&lock, ThreadStarted::new(id, &prompt, &[]))
        .unwrap();
    start_turn(&mut journal, 1, "run env");
    journal
        .assistant_message(
            1,
            0,
            &reply(vec![call("e", "bash")], StopReason::ToolUse),
            None,
        )
        .unwrap();
    journal
        .usage(1, "anthropic/claude-opus-5-5", llm::Usage::default(), 0)
        .unwrap();
    journal
        .tool_result(1, &result("e", "PATH=/usr/bin"), None)
        .unwrap();
    journal
        .append(RecordBody::TurnEnded {
            reason: None,
            turn: 1,
            outcome: TurnOutcome::Failed,
            error: Some("HTTP 401: invalid x-api-key".into()),
            changes: None,
        })
        .unwrap();
    start_turn(&mut journal, 2, "unfinished");
    drop(journal);
    let opened = store.open(&lock).unwrap();
    assert_eq!(opened.repair.interrupted_turn, Some(2));
    println!("CHILD-WROTE");
}

#[test]
fn journals_never_hold_the_api_keys_of_the_environment() {
    let fx = Fixture::new();
    // A guidance file, so the prompt snapshot carries real content
    fs::write(fx.workspace.join("AGENTS.md"), "Run the tests.\n").unwrap();
    let env = [
        ("CAPY_HOME", fx.home().root().as_os_str().to_owned()),
        ("CAPY_TEST_CHILD", fx.workspace.as_os_str().to_owned()),
        ("ANTHROPIC_API_KEY", OsString::from(FAKE_KEY)),
        ("OPENAI_API_KEY", OsString::from(FAKE_KEY)),
        ("DEEPSEEK_API_KEY", OsString::from(FAKE_KEY)),
    ];
    let (ok, out) = run_child(
        "thread::tests::child_writes_a_thread_with_keys_in_the_environment",
        &env,
    );
    assert!(ok, "{out}");
    assert!(out.contains("CHILD-WROTE"), "{out}");

    let mut files = Vec::new();
    collect_files(fx.home().root(), &mut files);
    assert!(files.iter().any(|f| f.ends_with("journal.jsonl")));
    for file in &files {
        let bytes = fs::read(file).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("CAPYTESTSECRET"),
            "{} holds the key",
            file.display()
        );
    }
    // The snapshot did keep the guidance
    let journal = files.iter().find(|f| f.ends_with("journal.jsonl")).unwrap();
    assert!(
        fs::read_to_string(journal)
            .unwrap()
            .contains("Run the tests.")
    );
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_files(&path, out);
        // Empty, and nobody can read it: bubblewrap puts it over closed files
        } else if !path.ends_with("run/closed") {
            out.push(path);
        }
    }
}

#[test]
fn the_record_shapes_match_the_design() {
    // Guards the on-disk names against accidental renames
    let record = |body| {
        serde_json::to_value(Record {
            seq: 1,
            ts: 2,
            body,
        })
        .unwrap()
    };
    assert_eq!(
        record(RecordBody::TurnStarted {
            turn: 1,
            model: "a/b".into(),
            effort: None,
            kind: None
        }),
        json!({"seq":1,"ts":2,"type":"turn_started","turn":1,"model":"a/b","effort":null})
    );
    assert_eq!(
        record(RecordBody::UserMessage(journal::UserMessage {
            turn: 1,
            client_msg_id: Some("m".into()),
            shown: "/skill pdf".into(),
            content: vec![
                UserPart::Text { text: "t".into() },
                UserPart::Image {
                    mime: "image/png".into(),
                    blob: "ab".into(),
                    width: Some(3),
                    height: None
                }
            ],
            waiting: None,
            tasks: Vec::new(),
            commands: Vec::new(),
            from_capy: false,
            note: false,
        })),
        json!({"seq":1,"ts":2,"type":"user_message","turn":1,"client_msg_id":"m","shown":"/skill pdf",
               "content":[{"type":"text","text":"t"},{"type":"image","mime":"image/png","blob":"ab","width":3}]})
    );
    assert_eq!(
        record(RecordBody::AssistantMessage {
            context_tokens: None,
            turn: 1,
            request: 0,
            message: StoredAssistant {
                content: vec![AssistantPart::Thinking {
                    text: "x".into(),
                    signature: None
                }],
                stop: "end_turn".into()
            }
        }),
        json!({"seq":1,"ts":2,"type":"assistant_message","turn":1,"request":0,
               "message":{"content":[{"type":"thinking","text":"x"}],"stop":"end_turn"}})
    );
    assert_eq!(
        record(RecordBody::Approval {
            turn: 1,
            approval_id: None,
            call_id: "c".into(),
            reason: None,
            allowed: false,
            by: ApprovalBy::Policy
        }),
        json!({"seq":1,"ts":2,"type":"approval","turn":1,"call_id":"c","reason":null,"allowed":false,"by":"policy"})
    );
    assert_eq!(
        record(RecordBody::ToolResult(journal::StoredToolResult {
            turn: 1,
            call_id: "c".into(),
            content: "no".into(),
            is_error: true,
            images: vec![],
            synthetic: Some(Synthetic::Denied)
        })),
        json!({"seq":1,"ts":2,"type":"tool_result","turn":1,"call_id":"c","content":"no","is_error":true,"synthetic":"denied"})
    );
}
