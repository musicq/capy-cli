//! What commands of the real binary can't do in the sandbox: answer an approval themselves, and see secrets. On Linux
//! once with each way that works there. Where no sandbox can start (in another one, say), these say so and pass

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

/// The state of the sandbox in this thread; false, with a word about it, when there is none
fn is_on(welcome: &Value) -> bool {
    let state = &welcome["thread"]["sandbox"]["state"];
    if state != "on" {
        eprintln!("not tested: no sandbox can start here ({state})");
    }
    state == "on"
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
        let works = is_on(&welcome);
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
        if !is_on(&welcome) {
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
        if !is_on(&welcome) {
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
