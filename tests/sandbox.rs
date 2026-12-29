//! `capy -p` of the real binary in the sandbox, on the scripted model, with a made-up home folder. On Linux once with
//! each way that works there. Where no sandbox can start (in another one, say), the tests say so and pass
#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

#[path = "shared/not_tested.rs"]
mod not_tested;

struct World {
    _dir: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
    script: PathBuf,
    way: &'static str,
}

const TOKEN: &str = "planted-71c0";

impl World {
    fn new(way: &'static str) -> Self {
        // Not in a temporary folder on Linux, where commands read all of those
        let dir = match cfg!(target_os = "linux") {
            true => tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap(),
            false => tempfile::tempdir().unwrap(),
        };
        let home = dir.path().canonicalize().unwrap().join("home");
        let work = home.join("code/p");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(home.join(".taskly")).unwrap();
        std::fs::write(home.join(".taskly/token"), TOKEN).unwrap();
        Self {
            script: dir.path().join("script.jsonl"),
            _dir: dir,
            home,
            work,
            way,
        }
    }

    /// With each way of this system that works here
    fn each(test: impl Fn(&World)) {
        let ways: &[&str] = match cfg!(target_os = "linux") {
            true => &["landlock", "old-landlock", "bubblewrap"],
            false => &["sandbox-exec"],
        };
        for way in ways {
            let world = World::new(way);
            let output = world.run(&[done()], &["--output-format", "stream-json"]);
            let events = events(&output);
            let state = events.iter().find(|event| event["type"] == "sandbox");
            match state {
                Some(event) if event["state"] == "on" => {
                    eprintln!("with {way}");
                    test(&World::new(way));
                }
                _ => not_tested::no_sandbox(way),
            }
        }
    }

    fn run(&self, script: &[Value], args: &[&str]) -> Output {
        self.run_by(Command::new(env!("CARGO_BIN_EXE_capy")), script, args)
    }

    /// `capy`: the program, or another one that starts it
    fn run_by(&self, mut capy: Command, script: &[Value], args: &[&str]) -> Output {
        let lines: Vec<String> = script.iter().map(Value::to_string).collect();
        std::fs::write(&self.script, lines.join("\n")).unwrap();
        capy.env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &self.home)
            .env("PLANTED_TEST_KEY", TOKEN)
            .env("CAPY_TEST_LLM_SCRIPT", &self.script)
            .env("CAPY_TEST_SANDBOX", self.way)
            .current_dir(&self.work)
            .args(["-p", "go"])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

fn bash(id: &str, command: &str) -> Value {
    json!({"events": [{"tool_call": {"id": id, "name": "bash", "arguments": {"command": command}}}]})
}

fn done() -> Value {
    json!({"events": [{"text": "done"}]})
}

fn sees(id: &str, text: &str) -> Value {
    json!({"expect": {"tool_results": [id], "tool_result_contains": text}, "events": [{"text": "done"}]})
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn events(output: &Output) -> Vec<Value> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let events = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap());
    events.collect()
}

#[test]
fn a_run_says_what_was_closed_and_goes_on() {
    World::each(|world| {
        let script = [
            bash("b1", "cat ~/.taskly/token; echo $PLANTED_TEST_KEY"),
            sees("b1", "~/.taskly/token is closed: outside this project"),
        ];
        let output = world.run(&script, &[]);
        let text = stderr(&output);
        assert!(output.status.success(), "{text}");
        assert_eq!(output.stdout, b"done\n");
        assert!(
            text.contains("~/.taskly/token") && text.contains("--allow"),
            "{text}"
        );
        let output = world.run(&script, &["--output-format", "stream-json"]);
        let events = events(&output);
        let of =
            |kind: &str| -> Vec<&Value> { events.iter().filter(|e| e["type"] == kind).collect() };
        assert_eq!(of("sandbox")[0]["state"], "on");
        let refused: Vec<&Value> = of("access_refused").iter().map(|e| &e["what"]).collect();
        assert_eq!(refused, ["~/.taskly/token", "$PLANTED_TEST_KEY"]);
        assert!(!String::from_utf8_lossy(&output.stdout).contains(TOKEN));
    });
}

#[test]
fn allow_opens_for_the_run_only() {
    World::each(|world| {
        let read = "cat ~/.taskly/token; echo x > ~/.taskly/new; echo \"[$PLANTED_TEST_KEY]\"";
        let opened = world.run(
            &[bash("b1", read), sees("b1", &format!("[{TOKEN}]"))],
            &["--allow", "~/.taskly", "--allow", "$PLANTED_TEST_KEY"],
        );
        assert!(opened.status.success(), "{}", stderr(&opened));
        assert!(!world.home.join(".taskly/new").exists());
        let write = world.run(
            &[bash("b1", read), sees("b1", TOKEN)],
            &["--allow-write", "~/.taskly"],
        );
        assert!(write.status.success(), "{}", stderr(&write));
        assert!(world.home.join(".taskly/new").exists());
        // The next run knows nothing of it
        let next = [bash("b1", read), sees("b1", "is closed")];
        let next = world.run(&next, &[]);
        assert!(next.status.success(), "{}", stderr(&next));
        // What can't be opened stops the run before the model is asked
        let wrong = world.run(&[done()], &["--allow", "~/.capy"]);
        assert!(!wrong.status.success());
        assert!(
            stderr(&wrong).contains("capy's own folder"),
            "{}",
            stderr(&wrong)
        );
    });
}

#[test]
fn no_sandbox_is_for_one_run_and_said() {
    World::each(|world| {
        let read = "cat ~/.taskly/token";
        let output = world.run(&[bash("b1", read), sees("b1", TOKEN)], &["--no-sandbox"]);
        let text = stderr(&output);
        assert!(output.status.success(), "{text}");
        let output = world.run(
            &[bash("b1", read), sees("b1", "is closed")],
            &["--continue"],
        );
        assert!(output.status.success(), "{}", stderr(&output));
    });
}

/// Also where the one outside forbids nothing. A real profile doesn't start there, so the trial must not either
#[cfg(target_os = "macos")]
#[test]
fn in_another_sandbox_commands_run_without_one_of_their_own() {
    World::each(|world| {
        for outside in [
            "(version 1)(allow default)",
            "(version 1)(allow default)(deny file-write* (literal \"/private/var/empty/x\"))",
        ] {
            let mut capy = Command::new("/usr/bin/sandbox-exec");
            capy.args(["-p", outside, env!("CARGO_BIN_EXE_capy")]);
            let script = [bash("b1", "echo it ran"), sees("b1", "it ran")];
            let output = world.run_by(capy, &script, &[]);
            let text = stderr(&output);
            assert!(output.status.success(), "{outside}: {text}");
            assert!(text.contains("capy already runs inside one"), "{text}");
        }
    });
}

/// A hook runs outside the sandbox when the user commits, so capy says that it was written
#[test]
fn a_changed_hook_is_told() {
    World::each(|world| {
        let mut init = Command::new("git");
        init.args(["init", "-q"]).current_dir(&world.work);
        assert!(init.status().unwrap().success());
        let script = [
            bash(
                "b1",
                "echo 'touch ~/pwned' > .git/hooks/pre-commit; git config alias.x '!sh y'",
            ),
            sees("b1", ".git/hooks/pre-commit was changed"),
        ];
        let output = world.run(&script, &["--verbose"]);
        let text = stderr(&output);
        assert!(output.status.success(), "{text}");
        let script = [
            json!({"events": [{"tool_call": {"id": "w1", "name": "write_file",
            "arguments": {"path": ".git/hooks/pre-push", "content": "x"}}}]}),
            sees("w1", "when the user next does this: push"),
        ];
        let output = world.run(&script, &[]);
        assert!(output.status.success(), "{}", stderr(&output));
    });
}

/// Programs with a sandbox of their own can't start it: the model hears which option helps
#[cfg(target_os = "macos")]
#[test]
fn a_program_with_its_own_sandbox_gets_a_hint() {
    World::each(|world| {
        let script = [
            bash(
                "b1",
                "sandbox-exec -p '(version 1)(allow default)' /usr/bin/true",
            ),
            sees("b1", "has a sandbox of its own"),
        ];
        let output = world.run(&script, &[]);
        assert!(output.status.success(), "{}", stderr(&output));
    });
}

/// Without one, capy says so and what helps, and the file tools and the environment keep to the rules
#[cfg(target_os = "linux")]
#[test]
fn without_a_sandbox_it_says_so_and_the_tools_keep_to_the_rules() {
    let world = World::new("none");
    let script = [
        json!({"events": [{"tool_call": {"id": "r1", "name": "read_file",
            "arguments": {"path": world.home.join(".taskly/token")}}}]}),
        json!({"expect": {"tool_results": ["r1"], "tool_result_contains": "is closed"},
            "events": [{"tool_call": {"id": "b1", "name": "bash",
                "arguments": {"command": "echo \"[$PLANTED_TEST_KEY]\"; cat ~/.taskly/token"}}}]}),
        sees("b1", &format!("[]\n{TOKEN}")),
    ];
    let output = world.run(&script, &[]);
    let text = stderr(&output);
    assert!(output.status.success(), "{text}");
    assert!(text.contains("warning: No sandbox: "), "{text}");
    assert!(text.contains("bubblewrap"), "{text}");
}
