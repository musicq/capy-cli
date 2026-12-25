//! `capy -p` of the real binary in the sandbox of macOS, on the scripted model, with a made-up home folder. Where no
//! sandbox can start (in another one, say), the tests say so and pass
#![cfg(target_os = "macos")]

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

struct World {
    _dir: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
    script: PathBuf,
}

const TOKEN: &str = "planted-71c0";

impl World {
    /// None where there is no sandbox
    fn new() -> Option<Self> {
        let works = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
            .output()
            .is_ok_and(|output| output.status.success());
        if !works {
            eprintln!("not tested: no sandbox can start here");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap().join("home");
        let work = home.join("code/p");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(home.join(".taskly")).unwrap();
        std::fs::write(home.join(".taskly/token"), TOKEN).unwrap();
        Some(Self {
            script: dir.path().join("script.jsonl"),
            _dir: dir,
            home,
            work,
        })
    }

    fn run(&self, script: &[Value], args: &[&str]) -> Output {
        let lines: Vec<String> = script.iter().map(Value::to_string).collect();
        std::fs::write(&self.script, lines.join("\n")).unwrap();
        Command::new(env!("CARGO_BIN_EXE_capy"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &self.home)
            .env("PLANTED_TEST_KEY", TOKEN)
            .env("CAPY_TEST_LLM_SCRIPT", &self.script)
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
    let Some(world) = World::new() else { return };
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
    let of = |kind: &str| -> Vec<&Value> { events.iter().filter(|e| e["type"] == kind).collect() };
    assert_eq!(of("sandbox")[0]["state"], "on");
    let refused: Vec<&Value> = of("access_refused").iter().map(|e| &e["what"]).collect();
    assert_eq!(refused, ["~/.taskly/token", "$PLANTED_TEST_KEY"]);
    assert!(!String::from_utf8_lossy(&output.stdout).contains(TOKEN));
}

#[test]
fn allow_opens_for_the_run_only() {
    let Some(world) = World::new() else { return };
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
}

#[test]
fn no_sandbox_is_for_one_run_and_said() {
    let Some(world) = World::new() else { return };
    let read = "cat ~/.taskly/token";
    let output = world.run(&[bash("b1", read), sees("b1", TOKEN)], &["--no-sandbox"]);
    let text = stderr(&output);
    assert!(output.status.success(), "{text}");
    let output = world.run(
        &[bash("b1", read), sees("b1", "is closed")],
        &["--continue"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
}
