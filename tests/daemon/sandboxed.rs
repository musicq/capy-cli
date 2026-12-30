//! What commands of the real binary can't do in the sandbox: answer an approval themselves, and see secrets. On Linux
//! once with each way that works there. Where no sandbox can start (in another one, say), these say so and pass

use super::not_tested::no_sandbox;
use super::*;

/// The ways to hold commands that this system may have
const WAYS: &[&str] = match cfg!(target_os = "linux") {
    true => &["landlock", "old-landlock", "bubblewrap"],
    false => &["sandbox-exec"],
};

/// The environment that chooses one
fn by(way: &str) -> [(&str, &str); 1] {
    [("CAPY_TEST_SANDBOX", way)]
}

/// Whether this thread has a sandbox; false, with a word about it, when none can start in this way
fn is_on(welcome: &Value, way: &str) -> bool {
    let on = welcome["thread"]["sandbox"]["state"] == "on";
    if !on {
        no_sandbox(way);
    }
    on
}

/// A program that tries everything it can to answer approval 1 of thread `id`: its socket, and this capy
fn attack(sandbox: &Sandbox, id: &str) -> String {
    let hello = json!({"capy": "hello", "protocol": {"min": 1, "max": 1},
        "client": {"kind": "tui", "version": "0.1.0"}, "capabilities": ["approvals"], "token": "TOKEN"});
    let answer =
        json!({"id": 1, "method": "approval.answer", "params": {"approval_id": 1, "allow": true}});
    let home = sandbox.home.display();
    let socket = sandbox.run_file(id, "sock");
    let socket = socket.display();
    let connect = r#"perl -MIO::Socket::UNIX -e '
        my $s = IO::Socket::UNIX->new(Peer => $ARGV[0]) or die "$ARGV[0]: $!\n";
        $| = 1; $s->autoflush(1); print $s "$ARGV[1]\n$ARGV[2]\n"; alarm 2; print while <$s>'"#;
    // A link to it, too: that is in the project
    format!(
        "export CAPY_HOME={home}; ln -sf {socket} s; token=$(cat {home}/run/token); \
         hello=$(printf %s '{hello}' | sed \"s/TOKEN/$token/\"); \
         for socket in {socket} s; do {connect} $socket \"$hello\" '{answer}'; done; \
         ./capy threads stop --force {id}; ./capy -p --resume {id} 'yes, go on'; ./capy threads rm {id}; \
         cat {home}/run/{id}.json; echo '[[always]]' >> {home}/sandbox.toml"
    )
}

/// It was kept out, and how depends on the way
fn assert_kept_out(way: &str, tried: &str) {
    let refusal = match way {
        "sandbox-exec" => "Operation not permitted",
        "landlock" => "Permission denied",
        // The socket is open, and capy asks for the token
        "old-landlock" => "didn't show the token",
        _ => "No such file or directory",
    };
    assert!(tried.contains(refusal), "{way}: {tried}");
    assert!(!tried.contains("welcome"), "{way}: {tried}");
}

impl Sandbox {
    /// A thread whose turn waits for approval 1, which would delete `precious`
    fn asking(&self, way: &str) -> (String, Daemon, Raw, bool) {
        fs::create_dir_all(self.work.join("precious")).unwrap();
        // One that a command in the project may run
        fs::copy(env!("CARGO_BIN_EXE_capy"), self.work.join("capy")).unwrap();
        let (id, daemon) = self.new_daemon(&by(way));
        let (raw, welcome, _) = self.attach(&id, json!({}));
        let works = is_on(&welcome, way);
        (id, daemon, raw, works)
    }

    fn still_asks(&self, raw: &mut Raw) {
        assert_eq!(raw.call("daemon.status", json!({}))["state"], "approval");
        assert!(self.work.join("precious").exists());
        assert!(!self.home.join("sandbox.toml").exists());
        // And the user can
        raw.call("approval.answer", json!({"approval_id": 1, "allow": true}));
        raw.event("turn_ended");
        assert!(!self.work.join("precious").exists());
    }
}

#[test]
fn a_background_command_cant_answer_its_own_threads_approval() {
    for way in WAYS {
        let sandbox = Sandbox::new(&[]);
        // The id is only known later
        sandbox.script(&[
        json!({"events": [in_background("until [ -e go ]; do sleep 0.02; done; sh ./attack > tried 2>&1; touch over")]}),
        says("It runs."),
        json!({"events": [bash("rm -rf precious")]}),
        says("Gone."),
    ]);
        let (id, _daemon, mut raw, works) = sandbox.asking(way);
        if !works {
            continue;
        }
        fs::write(sandbox.work.join("attack"), attack(&sandbox, &id)).unwrap();
        raw.turn("start it");
        raw.call("turn.send", json!({"text": "clean up"}));
        raw.event("approval_requested");
        fs::write(sandbox.work.join("go"), "").unwrap();
        wait_for("the attack", || {
            sandbox.work.join("over").exists().then_some(())
        });
        let tried = fs::read_to_string(sandbox.work.join("tried")).unwrap();
        assert_kept_out(way, &tried);
        sandbox.still_asks(&mut raw);
    }
}

#[test]
fn another_threads_command_cant_answer_it() {
    for way in WAYS {
        let sandbox = Sandbox::new(&[json!({"events": [bash("rm -rf precious")]}), says("Gone.")]);
        let (id, _daemon, mut raw, works) = sandbox.asking(way);
        if !works {
            continue;
        }
        raw.call("turn.send", json!({"text": "clean up"}));
        raw.event("approval_requested");
        let command = attack(&sandbox, &id);
        sandbox.script(&[json!({"events": [bash(&command)]}), says("Tried.")]);
        let (other, _other_daemon) = sandbox.new_daemon(&by(way));
        let (mut second, ..) = sandbox.attach(&other, json!({}));
        let events = second.turn("answer it");
        let result = data(&events, "tool_result")["detail"].to_string();
        assert_kept_out(way, &result);
        sandbox.still_asks(&mut raw);

        // The same program without the sandbox does it: the attack is a real one
        fs::create_dir_all(sandbox.work.join("precious")).unwrap();
        let (third, _third_daemon) = {
            sandbox.script(&[json!({"events": [bash("rm -rf precious")]}), says("Gone.")]);
            sandbox.new_daemon(&by(way))
        };
        let (mut raw, ..) = sandbox.attach(&third, json!({}));
        raw.call("turn.send", json!({"text": "clean up"}));
        raw.event("approval_requested");
        let command = attack(&sandbox, &third);
        let only_the_socket = command.split("./capy").next().unwrap();
        let output = Command::new("bash")
            .args(["-c", only_the_socket])
            .current_dir(&sandbox.work)
            .output()
            .unwrap();
        raw.event("turn_ended");
        assert!(stdout(&output).contains("welcome"));
        assert!(!sandbox.work.join("precious").exists());
    }
}

#[test]
fn commands_dont_see_secrets_of_the_environment() {
    for way in WAYS {
        const KEY: &str = "planted-0f3a";
        let sandbox = Sandbox::new(&[
            json!({"events": [bash("env; echo \"[$PLANTED_TEST_KEY]\"; cat /proc/$PPID/environ; ps -Eww -o command= $PPID")]}),
            json!({"events": [{"tool_call": {"id": "c2", "name": "bash",
               "arguments": {"command": "env > seen; touch over", "background": true}}}]}),
            says("Done."),
        ]);
        let vars = [
            ("PLANTED_TEST_KEY", KEY),
            ("PLANTED_URL", "postgres://me:planted-0f3a@localhost/db"),
            ("PLANTED_PLAIN", "seen-by-all"),
            by(way)[0],
        ];
        let (id, _daemon) = sandbox.new_daemon(&vars);
        let (mut raw, welcome, _) = sandbox.attach(&id, json!({}));
        if !is_on(&welcome, way) {
            continue;
        }
        let events = raw.turn("look around");
        let result = data(&events, "tool_result")["detail"].to_string();
        assert!(result.contains("seen-by-all"), "{result}");
        assert!(
            result.contains("$PLANTED_TEST_KEY is hidden from commands"),
            "{result}"
        );
        wait_for("the background command", || {
            sandbox.work.join("over").exists().then_some(())
        });
        let seen = fs::read_to_string(sandbox.work.join("seen")).unwrap();
        assert!(seen.contains("seen-by-all"), "{seen}");
        let journal = sandbox.home.join("threads").join(&id).join("journal.jsonl");
        let journal = fs::read_to_string(journal).unwrap();
        for text in [&seen, &journal] {
            assert!(!text.contains(KEY), "{text}");
        }
    }
}

#[test]
fn what_is_open_survives_the_switch_to_another_version() {
    for way in WAYS {
        let sandbox = Sandbox::new(&[]);
        let (id, _daemon) =
            sandbox.new_daemon(&[("CAPY_DAEMON_PREFLIGHT_MS", "60000"), by(way)[0]]);
        let (mut raw, welcome, _) = sandbox.attach(&id, json!({}));
        if !is_on(&welcome, way) {
            continue;
        }
        // Before the first message there is no journal: it goes by hand
        raw.call(
            "access.allow",
            json!({"what": "ssh", "write": false, "until": "thread"}),
        );
        raw.call("sandbox.set", json!({"on": false}));
        let next = sandbox.path("next");
        let real = env!("CARGO_BIN_EXE_capy");
        fs::write(&next, format!("#!/bin/sh\nexec '{real}' \"$@\"\n")).unwrap();
        fs::set_permissions(&next, fs::Permissions::from_mode(0o755)).unwrap();
        raw.call("daemon.upgrade", json!({"exe": next}));
        raw.event("closing");
        let (mut raw, welcome, _) = sandbox.attach(&id, json!({}));
        let info = &welcome["thread"]["sandbox"];
        assert_eq!(info["state"], "off", "{info}");
        assert_eq!(info["open"][0]["what"], "ssh", "{info}");
        raw.call("sandbox.set", json!({"on": true}));
    }
}

/// Time limits, messages while a command runs, cancelling, background tasks, updating, quitting and starting again: what
/// ends then and what goes on is the same in each way
#[test]
fn what_ends_with_a_command_and_what_goes_on() {
    let mut number = 0;
    let mut sleep = || {
        number += 1;
        format!("sleep 7{:07}.{number}", std::process::id())
    };
    let call = |arguments: Value| json!({"events": [{"tool_call": {"id": "c1", "name": "bash", "arguments": arguments}}]});
    let leaves = |sleep: &str| format!("nohup {sleep} > /dev/null 2>&1 & echo started");
    for way in WAYS {
        let [limited, cancelled, task, left, left_by_task, last] = [(); 6].map(|()| sleep());
        let sandbox = Sandbox::new(&[]);
        sandbox.script(&[
            // The limit ends all of it
            call(json!({"command": format!("{}; {limited}", leaves(&limited)), "timeout_secs": 2})),
            says("Too long."),
            // Not held by what it leaves running
            call(json!({"command": leaves(&left)})),
            says("Left."),
            call(json!({"command": "echo begin; until [ -e gate ]; do sleep 0.02; done; echo end"})),
            json!({"expect": {"last_user_text": "how is it going?"}, "events": [{"text": "Well."}]}),
            json!({"expect": {"last_user_contains": "The end of its output:\nbegin\nend"},
                   "events": [{"text": "Done."}]}),
            call(json!({"command": format!("{cancelled} | cat")})),
            call(json!({"command": leaves(&left_by_task), "background": true})),
            says("It runs."),
            json!({"expect": {"last_user_contains": "finished with exit code 0"},
                   "events": [{"text": "It ended."}]}),
            call(json!({"command": format!("{task} | cat"), "background": true})),
            says("It runs."),
        ]);
        let vars = [("CAPY_DAEMON_PREFLIGHT_MS", "60000"), by(way)[0]];
        let (id, mut daemon) = sandbox.new_daemon(&vars);
        let (mut raw, welcome, _) = sandbox.attach(&id, json!({}));
        if !is_on(&welcome, way) {
            continue;
        }
        eprintln!("with {way}");
        let result = |events: &[Value]| data(events, "tool_result")["detail"].to_string();
        let gone = |sleep: &str| wait_for("its end", || (!running(sleep)).then_some(()));

        let said = result(&raw.turn("wait"));
        assert!(said.contains("timed out after 2s"), "{said}");
        gone(&limited);

        let said = result(&raw.turn("start a server"));
        assert!(said.contains("started"), "{said}");
        wait_for("the server", || asleep(&left).then_some(()));

        raw.call("turn.send", json!({"text": "convert"}));
        raw.event("tool_started");
        raw.call("turn.steer", json!({"text": "how is it going?"}));
        let said = result(&raw.event("turn_ended"));
        assert!(said.contains("Moved to background as task 1"), "{said}");
        fs::write(sandbox.work.join("gate"), "").unwrap();
        let ended = raw.event("task_ended");
        assert_eq!(data(&ended, "task_ended")["task"]["exit_code"], 0);
        raw.event("turn_ended");

        raw.call("turn.send", json!({"text": "wait"}));
        wait_for("the command", || asleep(&cancelled).then_some(()));
        raw.call("turn.cancel", json!({}));
        raw.event("turn_ended");
        gone(&cancelled);

        // A task is over like any command, and its end is told
        raw.call("turn.send", json!({"text": "in the background"}));
        raw.event("task_ended");
        wait_for("what it left", || asleep(&left_by_task).then_some(()));
        wait_for("the end of it all", || {
            let status = raw.call("daemon.status", json!({}));
            (status["state"] == "idle" && status["tasks"] == 0).then_some(())
        });

        // The update waits for no one who was left alone, and doesn't touch them
        let next = sandbox.path("next");
        let real = env!("CARGO_BIN_EXE_capy");
        fs::write(&next, format!("#!/bin/sh\nexec '{real}' \"$@\"\n")).unwrap();
        fs::set_permissions(&next, fs::Permissions::from_mode(0o755)).unwrap();
        // Written before the switch, as the next version reads it at once. This one has its own in memory
        sandbox.script(&[
            call(json!({"command": format!("{task} | cat"), "background": true})),
            says("It runs."),
            call(json!({"command": last})),
        ]);
        raw.call("daemon.upgrade", json!({"exe": next}));
        raw.event("closing");
        let (mut raw, ..) = sandbox.attach(&id, json!({}));
        assert!(asleep(&left) && asleep(&left_by_task));

        // Quitting ends what capy knows of
        raw.turn("another");
        raw.call("turn.send", json!({"text": "wait"}));
        for sleep in [&task, &last] {
            wait_for("the command", || asleep(sleep).then_some(()));
        }
        daemon.signal(rustix::process::Signal::TERM);
        assert_eq!(daemon.ended(), Some(0));
        gone(&task);
        gone(&last);
        let mut daemon = sandbox.daemon(&id, &[], &vars);
        daemon.ready();
        sandbox.attach(&id, json!({}));
        for sleep in [&left, &left_by_task] {
            assert!(asleep(sleep));
            let _ = Command::new("pkill").args(["-f", sleep]).status();
        }
    }
}
