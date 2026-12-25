//! A daemon that becomes another version of itself (src/daemon/upgrade.rs).
//!
//! `cargo test` has only one capy, so the "next version" is a script around it that claims to be 0.99.0 when asked
//! (`--preflight`) and runs the same binary otherwise. scripts/test-upgrade.sh builds a real second binary that calls
//! itself 0.99.0 and runs these tests again with it (`CAPY_TEST_NEXT`), together with the ones that only make sense
//! then, which are ignored otherwise.

use std::os::unix::fs::MetadataExt;

use super::*;

const NOW: &str = env!("CARGO_PKG_VERSION");
const NEXT: &str = "0.99.0";
/// Tests wait for the preflight as long as it takes
const PATIENT: (&str, &str) = ("CAPY_DAEMON_PREFLIGHT_MS", "60000");

/// The real second binary, if there is one
fn second() -> Option<PathBuf> {
    std::env::var_os("CAPY_TEST_NEXT").map(PathBuf::from)
}

/// What the next version says it is once it runs
fn next_version() -> &'static str {
    if second().is_some() { NEXT } else { NOW }
}

impl Sandbox {
    /// An executable shell script
    fn program(&self, name: &str, body: &str) -> String {
        let path = self.path(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        // As the daemon sees it: /tmp is a link on macOS
        path.canonicalize().unwrap().to_str().unwrap().to_string()
    }

    /// The next version of capy
    fn next(&self) -> String {
        match second() {
            Some(exe) => exe.to_str().unwrap().to_string(),
            None => self.next_that("next", "", r#"exec "$real" "$@""#),
        }
    }

    /// The next version with a twist: `checked` runs at the end of a preflight that says yes, `adopt` instead of
    /// taking over
    fn next_that(&self, name: &str, checked: &str, adopt: &str) -> String {
        let real = second().unwrap_or_else(|| env!("CARGO_BIN_EXE_capy").into());
        let real = real.display();
        self.program(
            name,
            &format!(
                r#"real='{real}'
if [ "$2" = --preflight ]; then
  "$real" daemon --preflight | sed 's/"version":"[^"]*"/"version":"{NEXT}"/'
  {checked}
  exit 0
fi
{adopt}"#
            ),
        )
    }

    /// Wait until the daemon has switched this many times
    fn switched(&self, times: usize) {
        wait_for("the daemon to switch", || {
            (self.log().matches("now capy ").count() >= times).then_some(())
        });
    }
}

/// Send a request and return the whole reply, error or not
fn reply(raw: &mut Raw, method: &str, params: Value) -> Value {
    let id = raw.next_id;
    raw.next_id += 1;
    raw.line(json!({"id": id, "method": method, "params": params}));
    let mut events = raw.until(|line| line["id"] == id);
    let reply = events.pop().unwrap();
    raw.early.extend(events);
    reply
}

fn ask_upgrade(raw: &mut Raw, exe: &str) {
    let result = raw.call("daemon.upgrade", json!({"exe": exe}));
    assert_eq!(result, json!({"scheduled": true}));
}

/// Read to the end of a connection that an upgrade closes; the events before `closing`
fn sent_away(raw: &mut Raw) -> Vec<Value> {
    let mut lines = raw.event("closing");
    let closing = lines.pop().unwrap();
    assert_eq!(
        closing["data"],
        json!({"reason": "upgrade", "reconnect": true})
    );
    assert_eq!(raw.next(), None);
    lines
}

/// The text of the next notice
fn notice(raw: &mut Raw) -> String {
    let lines = raw.event("notice");
    let notice = lines.last().unwrap();
    notice["data"]["text"].as_str().unwrap().to_string()
}

fn inode(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().ino()
}

// ---------------------------------------------------------------------------------------------------------------
// The switch

#[test]
fn an_idle_daemon_becomes_the_version_of_its_client_in_the_same_process() {
    let sandbox = Sandbox::new(&[says("One.")]);
    let (id, daemon) = sandbox.new_daemon(&[PATIENT]);
    let (mut old, welcome, _) = sandbox.attach(&id, json!({}));
    let capabilities = welcome["capabilities"].as_array().unwrap();
    assert!(capabilities.contains(&json!("upgrade.exec")));
    let before = old.turn("one");
    let files = [
        sandbox.run_file(&id, "sock"),
        sandbox.run_file(&id, "lock"),
        sandbox.home.join("threads").join(&id).join("journal.jsonl"),
    ];
    let inodes = files.each_ref().map(|path| inode(path));
    let started = sandbox.info(&id).unwrap()["started_ms"].clone();
    // The next image starts its own script. It has the conversation
    sandbox.script(&[json!({"expect": {"messages": 3}, "events": [{"text": "Two."}]})]);

    // The user restarted one TUI into the new version
    let hello = json!({"client": {"kind": "tui", "version": NEXT, "exe": sandbox.next()}});
    let (mut new, welcome, _) = sandbox.attach(&id, hello.clone());
    assert_eq!(welcome["daemon"]["version"], NOW);
    sent_away(&mut new);
    sent_away(&mut old);

    // Both come back to the same socket, and only new events are replayed: none
    let resume = json!({"resume_after": last_seq(&before)});
    let (mut old, welcome, replay) = sandbox.attach(&id, resume.clone());
    assert_eq!(
        welcome["daemon"],
        json!({"version": next_version(), "pid": daemon.pid()})
    );
    assert_eq!(welcome["thread"]["state"], "idle");
    assert_eq!(replay.len(), 1, "{replay:#?}");
    let mut hello = hello;
    hello["resume_after"] = resume["resume_after"].clone();
    let (mut new, ..) = sandbox.attach(&id, hello);
    let news = format!("Background process updated to {}", next_version());
    assert_eq!(notice(&mut old), news);
    assert_eq!(notice(&mut new), news);
    // Whoever comes later wasn't there
    let (mut later, ..) = sandbox.attach(&id, json!({}));
    later.call("ping", json!({}));
    assert!(later.early.is_empty(), "{:?}", later.early);

    let info = sandbox.info(&id).unwrap();
    assert_eq!(
        (&info["version"], &info["pid"], &info["started_ms"]),
        (&json!(next_version()), &json!(daemon.pid()), &started)
    );
    assert_eq!(files.each_ref().map(|path| inode(path)), inodes);
    // The thread goes on, for old and new clients
    let after = old.turn("two");
    assert_eq!(deltas(&after), "Two.");
    assert_eq!(new.event("turn_ended"), after);
    let mut whole = durable(&before);
    whole.extend(durable(&after));
    sandbox.assert_complete(&whole);
    // It has become what the client wants: nothing more to do
    assert_eq!(new.call("daemon.status", json!({}))["upgrade"], Value::Null);
    assert_eq!(sandbox.log().matches("now capy ").count(), 1);
    // And it cleans up as before
    new.call("daemon.shutdown", json!({}));
    let mut daemon = daemon;
    assert_eq!(daemon.ended(), Some(0));
    assert!(sandbox.no_run_files(&id) && !files[1].exists());
}

#[test]
fn a_running_turn_finishes_before_the_switch() {
    let sandbox = Sandbox::new(&[]);
    let streaming = sandbox.path("streaming");
    let [sleeping, done] = ["sleeping", "slept"].map(|name| sandbox.work.join(name));
    let command = format!(
        "touch {}; sleep 1; echo slept | tee {}",
        sleeping.display(),
        done.display()
    );
    sandbox.script(&[
        json!({"events": [{"text": "Wait"}, {"wait_for_file": streaming}, {"text": " for it."}, bash(&command)]}),
        json!({"expect": {"tool_result_contains": "slept"}, "events": [{"text": "Done."}]}),
    ]);
    let (id, daemon) = sandbox.new_daemon(&[PATIENT]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.call("turn.send", json!({"text": "go"}));
    let mut seen = raw.event("text_delta");
    let next = sandbox.next();
    ask_upgrade(&mut raw, &next);
    let status = raw.call("daemon.status", json!({}));
    assert_eq!(
        (&status["state"], &status["version"]),
        (&json!("running"), &json!(NOW))
    );
    assert_eq!(status["upgrade"], next.as_str());
    // A second later it still streams, then runs the command
    std::thread::sleep(Duration::from_millis(500));
    assert!(!sandbox.log().contains("switching"));
    fs::write(&streaming, "").unwrap();
    wait_for("the command to run", || sleeping.exists().then_some(()));
    assert!(!sandbox.log().contains("switching"));
    seen.extend(sent_away(&mut raw));
    assert_eq!(fs::read_to_string(&done).unwrap(), "slept\n");
    assert_eq!(deltas(&seen), "Wait for it.Done.");
    assert_eq!(data(&seen, "tool_result")["is_error"], false);
    assert_eq!(data(&seen, "turn_ended")["outcome"], "completed");
    sandbox.assert_complete(&seen);
    let (_raw, welcome, mut replay) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["daemon"]["pid"], daemon.pid());
    replay.pop();
    assert_eq!(replay, durable(&seen));
}

#[test]
fn a_background_task_holds_the_switch_up() {
    let sandbox = Sandbox::new(&[]);
    let gate = sandbox.path("gate");
    let wait = format!("until [ -e {} ]; do sleep 0.02; done", gate.display());
    sandbox.script(&[
        json!({"events": [in_background(&wait)]}),
        says("It runs."),
        says("It's done."),
    ]);
    let (id, daemon) = sandbox.new_daemon(&[PATIENT]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.turn("start it");
    ask_upgrade(&mut raw, &sandbox.next());
    // Long enough for a switch, and this thread is idle
    std::thread::sleep(Duration::from_millis(1500));
    let status = raw.call("daemon.status", json!({}));
    assert_eq!(
        (&status["tasks"], &status["version"]),
        (&json!(1), &json!(NOW))
    );
    assert_eq!(sandbox.log().matches("now capy ").count(), 0);
    fs::write(&gate, "").unwrap();
    // First the reply that the end of the task starts
    let lines = sent_away(&mut raw);
    assert_eq!(data(&lines, "task_ended")["task"]["state"], "finished");
    assert_eq!(data(&lines, "turn_ended")["outcome"], "completed");
    sandbox.switched(1);
    let (_raw, welcome, _) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["daemon"]["version"], next_version());
    assert_eq!(welcome["daemon"]["pid"], daemon.pid());
    assert_eq!(welcome["thread"]["tasks"][0]["state"], "finished");
}

#[test]
fn a_pending_approval_holds_the_switch_up_and_survives_a_client_restart() {
    let sandbox = Sandbox::new(&[]);
    let precious = sandbox.work.join("precious");
    fs::create_dir(&precious).unwrap();
    sandbox.script(&[json!({"events": [bash("rm -rf precious")]}), says("Gone.")]);
    let (id, daemon) = sandbox.new_daemon(&[PATIENT]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.call("turn.send", json!({"text": "clean up"}));
    let asked = raw.event("approval_requested").pop().unwrap()["data"].clone();
    drop(raw);

    // The restarted client is newer, finds the question, and nothing happens while it thinks
    let hello = json!({"client": {"kind": "tui", "version": NEXT, "exe": sandbox.next()}});
    let (mut raw, welcome, replay) = sandbox.attach(&id, hello);
    assert_eq!(welcome["thread"]["state"], "approval");
    let pending = &data(&replay, "synced")["turn"]["pending_approval"];
    assert_eq!(pending, &asked);
    std::thread::sleep(Duration::from_millis(500));
    let status = raw.call("daemon.status", json!({}));
    assert_eq!(
        (&status["state"], &status["upgrade"]),
        (&json!("approval"), &json!(NEXT))
    );
    let answer = json!({"approval_id": asked["approval_id"], "allow": true});
    raw.call("approval.answer", answer.clone());
    let seen = sent_away(&mut raw);
    assert_eq!(data(&seen, "turn_ended")["outcome"], "completed");
    assert!(!precious.exists());
    // The answer is part of the thread, and too late to give again
    let (mut raw, welcome, replay) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["daemon"]["pid"], daemon.pid());
    assert_eq!(data(&replay, "approval_resolved")["allowed"], true);
    let late = reply(&mut raw, "approval.answer", answer);
    assert_eq!(late["error"]["code"], "stale");
}

#[test]
fn messages_sent_around_switches_arrive_once() {
    const MESSAGES: usize = 30;
    let script = vec![says("Ok."); MESSAGES];
    let sandbox = Sandbox::new(&script);
    let (id, daemon) = sandbox.new_daemon(&[PATIENT]);
    let next = sandbox.next();
    let socket = sandbox.run_file(&id, "sock");
    // Connecting is never refused, whatever the daemon is doing
    let connect = || {
        let mut raw = Raw::new(UnixStream::connect(&socket).unwrap(), sandbox.token());
        raw.line(json!({"capy": "hello", "protocol": {"min": 1, "max": 1},
            "client": {"kind": "tui", "version": NOW}, "capabilities": ["approvals"],
            "token": sandbox.token()}));
        raw
    };
    let mut raw = connect();
    let mut switches = 0;
    for n in 0..MESSAGES {
        let send = json!({"id": 1000 + n, "method": "turn.send",
            "params": {"text": format!("message {n}"), "client_msg_id": format!("m{n}")}});
        // Like a client: until there is an answer, send it again, on a new connection if the old one is gone
        'sending: loop {
            let sent = raw
                .reader
                .get_mut()
                .write_all(format!("{send}\n").as_bytes());
            while sent.is_ok()
                && let Some(line) = raw.next()
            {
                if line["id"] != send["id"] {
                    continue;
                }
                match line["error"]["code"].as_str() {
                    None => break 'sending,
                    // The turn before may not be over yet
                    Some("upgrading" | "busy") => std::thread::sleep(Duration::from_millis(2)),
                    Some(code) => panic!("{code}"),
                }
                continue 'sending;
            }
            raw = connect();
        }
        if n % 5 == 0 {
            // Then send the next message while the daemon is in the middle of it
            let ask = json!({"id": 1, "method": "daemon.upgrade", "params": {"exe": next}});
            raw.line(ask);
            switches += 1;
            wait_for("the switch to begin", || {
                (sandbox.log().matches("switching from").count() == switches).then_some(())
            });
        }
    }
    let (mut last, welcome, _) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["daemon"]["pid"], daemon.pid());
    // Let the last turn end
    wait_for("the thread to be idle", || {
        let status = last.call("daemon.status", json!({}));
        (status["state"] == "idle").then_some(())
    });
    let (_raw, _, mut replay) = sandbox.attach(&id, json!({}));
    replay.pop();
    sandbox.assert_complete(&replay);
    let shown: Vec<&str> = replay
        .iter()
        .filter(|line| line["event"] == "user_message")
        .map(|line| line["data"]["shown"].as_str().unwrap())
        .collect();
    let expected: Vec<String> = (0..MESSAGES).map(|n| format!("message {n}")).collect();
    assert_eq!(shown, expected);
    let ended: Vec<&Value> = replay
        .iter()
        .filter(|line| line["event"] == "turn_ended")
        .map(|line| &line["data"]["outcome"])
        .collect();
    assert_eq!(ended, vec!["completed"; MESSAGES]);
    assert_eq!(sandbox.log().matches("now capy ").count(), switches);
}

#[test]
fn a_thread_without_a_message_keeps_its_model() {
    let sandbox = Sandbox::new(&[]);
    let (id, _daemon) = sandbox.new_daemon(&[PATIENT]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    let models = raw.call("models.list", json!({}))["models"].clone();
    let model = models
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["efforts"].as_array().is_some_and(|e| e.len() > 1))
        .unwrap();
    let name = format!(
        "{}/{}",
        model["provider"].as_str().unwrap(),
        model["id"].as_str().unwrap()
    );
    let effort = model["efforts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effort| **effort != model["effort"])
        .unwrap();
    raw.call(
        "thread.set_model",
        json!({"model": name, "effort": effort, "save": false}),
    );
    let next = sandbox.next();
    ask_upgrade(&mut raw, &next);
    sent_away(&mut raw);
    let (_raw, welcome, _) = sandbox.attach(&id, json!({}));
    let kept = &welcome["thread"]["model"];
    assert_eq!(
        (&kept["id"], &kept["effort"]),
        (&model["id"], effort),
        "{kept}"
    );
    assert_eq!(welcome["thread"]["thread_id"], Value::Null);
    assert!(!sandbox.home.join("threads").join(&id).exists());
}

// ---------------------------------------------------------------------------------------------------------------
// When it doesn't work

#[test]
fn a_failed_preflight_leaves_the_daemon_alone() {
    let sandbox = Sandbox::new(&[says("One.")]);
    let (id, daemon) = sandbox.new_daemon(&[PATIENT]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    let answer = |answer: Value| format!("echo '{answer}'");
    let good =
        json!({"version": NEXT, "protocol": {"min": 1, "max": 1}, "handover": [1], "journal": [1]});
    let but = |field: &str, value: Value| {
        let mut answer = good.clone();
        answer[field] = value;
        answer
    };
    for (n, (body, problem)) in [
        // An older capy, which knows neither the flag nor what it is for
        ("exit 2".to_string(), "can't take over a running thread"),
        ("echo hello".to_string(), "makes no sense"),
        (
            answer(but("handover", json!([2]))),
            "read this version's handover",
        ),
        (
            answer(but("journal", json!([7]))),
            "read this version's journals",
        ),
        (answer(but("version", json!("0.0.1"))), "is older than"),
    ]
    .into_iter()
    .enumerate()
    {
        let exe = sandbox.program(&format!("bad{n}"), &body);
        ask_upgrade(&mut raw, &exe);
        let text = notice(&mut raw);
        assert!(text.contains(problem), "{text}");
        assert!(text.contains(&format!("stays on capy {NOW}")), "{text}");
        assert_eq!(raw.call("daemon.status", json!({}))["upgrade"], Value::Null);
    }
    // What can be seen at once is refused at once
    let open = sandbox.program("open", "exit 0");
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
    for (exe, problem) in [
        ("capy", "not an absolute path"),
        ("/no/such/capy", "No such file"),
        ("/tmp", "not an executable file"),
        (open.as_str(), "can be changed by any user"),
    ] {
        let reply = reply(&mut raw, "daemon.upgrade", json!({"exe": exe}));
        assert_eq!(reply["error"]["code"], "invalid_params");
        let text = reply["error"]["message"].as_str().unwrap();
        assert!(text.contains(problem), "{text}");
    }
    // The connection was there all along
    assert_eq!(deltas(&raw.turn("one")), "One.");
    assert_eq!(sandbox.info(&id).unwrap()["pid"], daemon.pid());
    assert!(!sandbox.log().contains("switching"));
}

#[test]
fn a_preflight_that_hangs_is_given_up() {
    let sandbox = Sandbox::new(&[says("One.")]);
    let (id, _daemon) = sandbox.new_daemon(&[("CAPY_DAEMON_PREFLIGHT_MS", "300")]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    let pid = sandbox.path("pid");
    let exe = sandbox.program(
        "hangs",
        &format!("echo $$ > {}\nexec sleep 60", pid.display()),
    );
    ask_upgrade(&mut raw, &exe);
    let text = notice(&mut raw);
    assert!(text.contains("no answer within 300ms"), "{text}");
    assert_eq!(deltas(&raw.turn("one")), "One.");
    // And doesn't stay around, if it got as far as starting
    if let Ok(pid) = fs::read_to_string(&pid) {
        let pid: i64 = pid.trim().parse().unwrap();
        wait_for("it to be gone", || {
            (!command_line(pid).contains("sleep")).then_some(())
        });
    }
}

#[test]
fn a_client_whose_binary_fails_is_told_once() {
    let sandbox = Sandbox::new(&[]);
    let env = [PATIENT, ("CAPY_DAEMON_RECHECK_MS", "50")];
    let (id, _daemon) = sandbox.new_daemon(&env);
    let tries = sandbox.path("tries");
    let exe = sandbox.program("bad", &format!("echo >> {}; exit 1", tries.display()));
    let hello = json!({"client": {"kind": "tui", "version": NEXT, "exe": exe}});
    let (mut raw, ..) = sandbox.attach(&id, hello);
    assert!(notice(&mut raw).contains("can't take over"));
    // It is tried again now and then, quietly
    wait_for("some more tries", || {
        let tries = fs::read_to_string(&tries).unwrap();
        (tries.lines().count() > 3).then_some(())
    });
    raw.call("ping", json!({}));
    assert!(raw.early.is_empty(), "{:?}", raw.early);
}

#[test]
fn a_failed_exec_leaves_the_daemon_serving() {
    let sandbox = Sandbox::new(&[says("One."), says("Two.")]);
    let pids = mcp_server(&sandbox);
    let (id, daemon) = sandbox.new_daemon(&[PATIENT]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    let before = raw.turn("one");
    // It passes, and then can't be started any more
    let next = sandbox.next_that("next", r#"chmod -x "$0""#, "");
    ask_upgrade(&mut raw, &next);
    sent_away(&mut raw);
    let hello = json!({"resume_after": last_seq(&before)});
    let (mut raw, welcome, _) = sandbox.attach(&id, hello);
    assert_eq!(
        welcome["daemon"],
        json!({"version": NOW, "pid": daemon.pid()})
    );
    let text = notice(&mut raw);
    assert!(text.contains("couldn't be started"), "{text}");
    assert_eq!(sandbox.info(&id).unwrap()["version"], NOW);
    // Nothing is lost: the same process, script and conversation, and its MCP server is back
    assert_eq!(deltas(&raw.turn("two")), "Two.");
    connected(&mut raw);
    assert_eq!(pids().len(), 2);
    // A client hanging up doesn't take the daemon with it. (exec could have left SIGPIPE deadly)
    for _ in 0..20 {
        let mut gone = sandbox.connect(&id);
        gone.line(json!({"capy": "hello", "protocol": {"min": 1, "max": 1},
            "client": {"kind": "tui", "version": NOW}, "token": sandbox.token()}));
    }
    raw.call("ping", json!({}));
}

#[test]
fn without_a_readable_handover_the_next_version_starts_cold() {
    let sandbox = Sandbox::new(&[says("One.")]);
    let secret = "sk-never-to-be-written";
    let env = [PATIENT, ("ANTHROPIC_API_KEY", secret)];
    let (id, daemon) = sandbox.new_daemon(&env);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    let before = raw.turn("one");
    sandbox.script(&[json!({"expect": {"messages": 3}, "events": [{"text": "Two."}]})]);
    // Keep what was handed over, and pass on something else
    let kept = sandbox.path("handover.json");
    let next = sandbox.next_that(
        "next",
        "",
        &format!(
            r#"echo "$*" > {args}
while [ "$1" != --handover-fd ]; do set -- "$@" "$1"; shift; done
cat /dev/fd/$2 > {kept}
exec 9</dev/null
shift 2
exec "$real" "$@" --handover-fd 9"#,
            args = sandbox.path("args").display(),
            kept = kept.display(),
        ),
    );
    ask_upgrade(&mut raw, &next);
    sent_away(&mut raw);
    let (mut raw, welcome, mut replay) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["daemon"]["pid"], daemon.pid());
    assert!(sandbox.log().contains("starting cold"), "{}", sandbox.log());
    replay.pop();
    assert_eq!(replay, durable(&before));
    assert_eq!(deltas(&raw.turn("two")), "Two.");

    // This is the interface between versions
    let args = fs::read_to_string(sandbox.path("args")).unwrap();
    let words: Vec<&str> = args.split_whitespace().collect();
    let flags = [
        words[0], words[1], words[2], words[3], words[4], words[6], words[8],
    ];
    let known = [
        "daemon",
        "--thread",
        &id,
        "--adopt",
        "--listener-fd",
        "--lock-fd",
        "--handover-fd",
    ];
    assert_eq!((flags, words.len()), (known, 10));
    let text = fs::read_to_string(&kept).unwrap();
    assert!(!text.contains(secret));
    let handover: Value = serde_json::from_str(&text).unwrap();
    let fields: Vec<&String> = handover.as_object().unwrap().keys().collect();
    let expected = [
        "clients",
        "efforts",
        "floor",
        "format",
        "from_version",
        "last_approval",
        "linger_deadline_ms",
        "model",
        "thread",
    ];
    assert_eq!(fields, expected);
    assert_eq!(
        (&handover["format"], &handover["thread"]),
        (&json!(1), &json!(id))
    );
    // It left no file behind
    let names: Vec<_> = fs::read_dir(sandbox.home.join("run"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains("handover"))
        .collect();
    assert_eq!(names, Vec::<String>::new());
}

#[test]
fn a_conversation_that_is_only_in_memory_is_not_given_up() {
    let sandbox = Sandbox::new(&[says("One."), says("Two.")]);
    fs::create_dir(&sandbox.home).unwrap();
    let config = sandbox.home.join("config.toml");
    fs::write(config, "[threads]\npersist = false\n").unwrap();
    let (id, _daemon) = sandbox.new_daemon(&[PATIENT]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.turn("one");
    let next = sandbox.next();
    ask_upgrade(&mut raw, &next);
    let text = notice(&mut raw);
    assert!(text.contains("isn't saved and would be lost"), "{text}");
    assert_eq!(deltas(&raw.turn("two")), "Two.");
}

// ---------------------------------------------------------------------------------------------------------------
// MCP servers

/// Configure one MCP server. The pids it had so far
fn mcp_server(sandbox: &Sandbox) -> impl Fn() -> Vec<i64> {
    let pids = sandbox.path("mcp-pids");
    let fake = Path::new(env!("CARGO_BIN_EXE_capy")).with_file_name("examples/fake_mcp_server");
    assert!(fake.is_file(), "cargo test builds {}", fake.display());
    let server = sandbox.program(
        "server",
        &format!("echo $$ >> {}\nexec '{}'", pids.display(), fake.display()),
    );
    fs::create_dir_all(&sandbox.home).unwrap();
    fs::set_permissions(&sandbox.home, fs::Permissions::from_mode(0o700)).unwrap();
    let config = format!("[mcp_servers.fake]\ncommand = \"{server}\"\n");
    fs::write(sandbox.home.join("config.toml"), config).unwrap();
    move || {
        let pids = fs::read_to_string(&pids).unwrap_or_default();
        pids.lines().map(|pid| pid.parse().unwrap()).collect()
    }
}

/// Wait until the server is connected
fn connected(raw: &mut Raw) {
    wait_for("the MCP server", || {
        let status = raw.call("daemon.status", json!({}));
        (status["mcp"][0]["state"] == "connected").then_some(())
    });
}

#[test]
fn mcp_servers_are_stopped_and_started_again() {
    let sandbox = Sandbox::new(&[]);
    let pids = mcp_server(&sandbox);
    let (id, daemon) = sandbox.new_daemon(&[PATIENT]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    connected(&mut raw);
    let next = sandbox.next();
    ask_upgrade(&mut raw, &next);
    sent_away(&mut raw);
    sandbox
        .script(&[json!({"expect": {"tools": ["mcp__fake__echo"]}, "events": [{"text": "Hi."}]})]);
    let (mut raw, welcome, _) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["daemon"]["pid"], daemon.pid());
    connected(&mut raw);
    let pids = pids();
    assert_eq!(pids.len(), 2);
    // Gone, not a zombie either
    assert_eq!(command_line(pids[0]).trim(), "");
    assert!(command_line(pids[1]).contains("fake_mcp_server"));
}

// ---------------------------------------------------------------------------------------------------------------
// `current`, and other versions

/// Install the next version as the updater does, and this one as the version before it
fn install(sandbox: &Sandbox, current: &str) {
    for (version, exe) in [
        (NOW, env!("CARGO_BIN_EXE_capy").to_string()),
        (NEXT, sandbox.next()),
    ] {
        let dir = sandbox.home.join("versions").join(version);
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(exe, dir.join("capy")).unwrap();
    }
    fs::set_permissions(&sandbox.home, fs::Permissions::from_mode(0o700)).unwrap();
    point_current(sandbox, current);
}

fn point_current(sandbox: &Sandbox, version: &str) {
    let tmp = sandbox.home.join("current.tmp");
    std::os::unix::fs::symlink(format!("versions/{version}"), &tmp).unwrap();
    fs::rename(tmp, sandbox.home.join("current")).unwrap();
}

#[test]
fn an_unattended_daemon_follows_current() {
    let sandbox = Sandbox::new(&[says("One.")]);
    install(&sandbox, NOW);
    let env = [PATIENT, ("CAPY_DAEMON_RECHECK_MS", "50")];
    let (id, daemon) = sandbox.new_daemon(&env);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.turn("one");
    point_current(&sandbox, NEXT);
    // Not ahead of the client the user is looking at
    std::thread::sleep(Duration::from_millis(500));
    raw.call("ping", json!({}));
    assert!(!sandbox.log().contains("switching"));
    point_current(&sandbox, NOW);
    drop(raw);
    wait_for("the client to be gone", || {
        sandbox.log().contains(": left").then_some(())
    });
    std::thread::sleep(Duration::from_millis(200));
    assert!(!sandbox.log().contains("switching"));
    // Nobody is there when the updater flips it
    point_current(&sandbox, NEXT);
    sandbox.switched(1);
    let (mut raw, welcome, _) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["daemon"]["pid"], daemon.pid());
    // Nobody was sent away, so there is nothing to explain
    raw.call("ping", json!({}));
    assert!(raw.early.is_empty(), "{:?}", raw.early);
}

#[test]
fn a_version_the_user_rolled_back_from_is_not_followed() {
    let sandbox = Sandbox::new(&[]);
    install(&sandbox, NOW);
    let state = json!({"skip": [NEXT]}).to_string();
    fs::write(sandbox.home.join("update.json"), state).unwrap();
    let (id, _daemon) = sandbox.new_daemon(&[PATIENT, ("CAPY_DAEMON_RECHECK_MS", "50")]);
    let hello = json!({"client": {"kind": "tui", "version": NEXT, "exe": sandbox.next()}});
    let (mut raw, ..) = sandbox.attach(&id, hello);
    assert_eq!(raw.call("daemon.status", json!({}))["upgrade"], Value::Null);
    std::thread::sleep(Duration::from_millis(300));
    raw.call("ping", json!({}));
    assert!(!sandbox.log().contains("switching"));
}

#[test]
fn a_client_the_daemon_is_too_old_for_makes_it_switch() {
    let sandbox = Sandbox::new(&[]);
    let gate = sandbox.path("go");
    sandbox.script(&[json!({"events": [{"wait_for_file": gate}, {"text": "One."}]})]);
    let (id, daemon) = sandbox.new_daemon(&[PATIENT]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.call("turn.send", json!({"text": "one"}));
    let hello = json!({"protocol": {"min": 2, "max": 3},
        "client": {"kind": "tui", "version": NEXT, "exe": sandbox.next()}});
    let mut newer = sandbox.connect(&id);
    let refusal = newer.hello(hello.clone());
    assert_eq!(refusal["capy"], "incompatible");
    assert_eq!(
        (&refusal["busy"], &refusal["will_upgrade"]),
        (&json!(true), &json!(true))
    );
    let text = refusal["message"].as_str().unwrap();
    assert!(text.contains("switches when its turn ends"), "{text}");
    assert_eq!(newer.next(), None);
    // It left, and the daemon remembers
    fs::write(&gate, "").unwrap();
    let seen = sent_away(&mut raw);
    assert_eq!(data(&seen, "turn_ended")["outcome"], "completed");
    sandbox.switched(1);
    // (This one speaks no newer protocol either, and there is nothing left to switch to)
    let refusal = sandbox.connect(&id).hello(hello);
    assert_eq!(refusal["daemon"]["pid"], daemon.pid());
    assert_eq!(refusal["will_upgrade"], false);
}

#[test]
fn sigterm_ends_the_next_version_too() {
    let sandbox = Sandbox::new(&[]);
    let (id, mut daemon) = sandbox.new_daemon(&[PATIENT]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    let next = sandbox.next();
    ask_upgrade(&mut raw, &next);
    sent_away(&mut raw);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    daemon.signal(rustix::process::Signal::TERM);
    let end = raw.event("closing");
    assert_eq!(data(&end, "closing")["reason"], "shutdown");
    assert_eq!(daemon.ended(), Some(0));
    assert!(sandbox.no_run_files(&id));
}

/// `capy -p` of this version and of the next, each with a daemon of the other
#[test]
#[ignore = "needs a second binary: scripts/test-upgrade.sh"]
fn versions_talk_to_each_other() {
    let next = second().expect("CAPY_TEST_NEXT");
    let sandbox = Sandbox::new(&[says("One."), says("Two."), says("Three.")]);
    let print = |exe: &Path, args: &[&str]| {
        let mut command = Command::new(exe);
        let like = sandbox.print(args);
        command.args(like.get_args()).env_clear();
        for (name, value) in like.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        let output = command
            .current_dir(&sandbox.work)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        stdout(&output).trim().to_string()
    };
    let old = PathBuf::from(env!("CARGO_BIN_EXE_capy"));
    let (id, daemon) = sandbox.new_daemon(&[PATIENT]);
    let (mut raw, welcome, _) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["daemon"]["version"], NOW);
    assert_eq!(deltas(&raw.turn("zero")), "One.");
    // The newer client: the daemon doesn't switch under its feet
    assert_eq!(print(&next, &["--resume", &id[..], "one"][..]), "Two.");
    assert_eq!(raw.call("daemon.status", json!({}))["version"], NOW);
    // The older client
    ask_upgrade(&mut raw, next.to_str().unwrap());
    sent_away(&mut raw);
    let (_raw, welcome, _) = sandbox.attach(&id, json!({}));
    assert_eq!(
        welcome["daemon"],
        json!({"version": NEXT, "pid": daemon.pid()})
    );
    assert_eq!(print(&old, &["--resume", &id[..], "again"][..]), "One.");
}

#[test]
#[ignore = "needs a second binary: scripts/test-upgrade.sh"]
fn a_rollback_takes_the_daemons_along() {
    let sandbox = Sandbox::new(&[says("One.")]);
    install(&sandbox, NEXT);
    let mut daemons = Vec::new();
    for _ in 0..2 {
        let (id, daemon) = sandbox.new_daemon(&[PATIENT]);
        let (mut raw, ..) = sandbox.attach(&id, json!({}));
        raw.turn("one");
        daemons.push((id, daemon, raw));
    }
    // The first follows its client to the next version, the second stays on this one
    let (id, daemon, mut raw) = daemons.remove(0);
    let hello = json!({"client": {"kind": "tui", "version": NEXT, "exe": sandbox.next()}});
    let (_new, ..) = sandbox.attach(&id, hello.clone());
    sent_away(&mut raw);
    let (mut raw, welcome, _) = sandbox.attach(&id, hello.clone());
    assert_eq!(welcome["daemon"]["version"], NEXT);
    raw.event("notice");

    let output = sandbox.capy(&["update", "--rollback"]).output().unwrap();
    let text = stdout(&output);
    assert!(output.status.success(), "{text}{}", stderr(&output));
    assert!(
        text.contains(&format!("Switched from capy {NEXT} back to {NOW}")),
        "{text}"
    );
    assert!(
        text.contains(&format!("of 1 thread switches back to {NOW}")),
        "{text}"
    );
    sent_away(&mut raw);
    // The window that is still open runs the abandoned version. It doesn't pull the daemon back up
    let (mut raw, welcome, _) = sandbox.attach(&id, hello);
    assert_eq!(
        welcome["daemon"],
        json!({"version": NOW, "pid": daemon.pid()})
    );
    assert_eq!(
        notice(&mut raw),
        format!("Background process switched back to {NOW}")
    );
    assert_eq!(raw.call("daemon.status", json!({}))["upgrade"], Value::Null);
    std::thread::sleep(Duration::from_millis(300));
    raw.call("ping", json!({}));
    assert_eq!(sandbox.log().matches("now capy ").count(), 2);
}
