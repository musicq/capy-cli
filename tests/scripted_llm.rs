//! Run the real binary against the scripted test provider (CAPY_TEST_LLM_SCRIPT), with no network and no key.
//! Every run gets an empty HOME and workspace in a temporary directory, so nothing touches the real ~/.capy.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use serde_json::{Value, json};

use processes::{is_asleep, is_running, leader, long_sleep};

#[path = "shared/leftovers.rs"]
mod leftovers;
#[path = "shared/processes.rs"]
mod processes;

struct Sandbox {
    dir: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
    script: PathBuf,
}

impl Sandbox {
    fn new(script: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(work.join("src")).unwrap();
        std::fs::write(work.join("notes.txt"), "hello\n").unwrap();
        let script_path = dir.path().join("script.jsonl");
        std::fs::write(&script_path, script).unwrap();
        Self {
            dir,
            home,
            work,
            script: script_path,
        }
    }

    /// `capy -p` with a clean environment: only PATH (bash needs it), the temporary HOME and the script
    fn capy(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_capy"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("CAPY_TEST_LLM_SCRIPT", &self.script)
            .env("CAPY_TEST_PATIENCE", "30")
            .current_dir(&self.work)
            .arg("-p")
            .args(args)
            .stdin(Stdio::null());
        command
    }

    fn run_json(&self, prompt: &str) -> (Output, Value) {
        let output = self
            .capy(&[prompt, "--output-format", "json"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let result = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!(
                "stdout isn't one JSON object ({e}): {stdout}\nstderr: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output, result)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        leftovers::clear(&self.home.join(".capy"), self.dir.path());
    }
}

fn assert_no_capy_home_written(home: &Path) {
    // -p never writes history or config; the scripted model must not be saved either
    assert!(!home.join(".capy/config.toml").exists());
}

#[test]
fn a_turn_with_a_tool_call() {
    let sandbox = Sandbox::new(concat!(
        "# request 1: the user's task arrives; the model lists the workspace\n",
        r#"{"expect":{"last_user_text":"what is in this folder?","tools":["ls","bash"],"messages":1},"#,
        r#""events":[{"thinking":"Use ls."},{"text":"Let me look."},{"tool_call":{"id":"call_1","name":"ls"}},{"tool_args":"{\"path\":"},{"tool_args":"\".\"}"},{"usage":{"input":100,"output":20}}]}"#,
        "\n",
        "# request 2: capy sends the ls output back\n",
        r#"{"expect":{"tool_results":["call_1"],"tool_result_contains":"notes.txt","messages":3},"#,
        r#""events":[{"pause_ms":20},{"text":"It has notes.txt "},{"text":"and src/."},{"usage":{"input":150,"cache_read":40,"output":10}}]}"#,
        "\n",
    ));
    let (output, result) = sandbox.run_json("what is in this folder?");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{result}\n{stderr}");
    assert_eq!(result["type"], "result");
    assert_eq!(result["result"], "It has notes.txt and src/.");
    assert_eq!(result["model"], "test/scripted");
    assert_eq!(result["effort"], Value::Null);
    assert_eq!(result["turns"], 2);
    assert_eq!(result["tool_calls"], 1);
    assert_eq!(result["is_error"], false);
    assert_eq!(
        result["usage"],
        serde_json::json!({"input": 250, "output": 30, "cache_read": 40, "cache_write": 0})
    );
    // Documented test prices: $1 input, $2 output, $0.10 cache read per million tokens
    let cost = result["cost_usd"].as_f64().unwrap();
    assert!((cost - 0.000314).abs() < 1e-9, "{cost}");
    assert_no_capy_home_written(&sandbox.home);
}

#[test]
fn a_reply_cut_off_by_a_full_window_fails_the_run() {
    let sandbox = Sandbox::new(concat!(
        r#"{"events":[{"text":"The first half"}],"stop":"model_context_window_exceeded"}"#,
        "\n",
        r#"{"events":[{"text":"Writing."},{"tool_call":{"id":"c1","name":"write_file","arguments":{"path":"new.txt","content":"half"}}}],"stop":"model_context_window_exceeded"}"#,
    ));
    let (output, result) = sandbox.run_json("go");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(result["is_error"], true);
    assert_eq!(result["result"], "The first half");
    assert_eq!(
        result["error"],
        "the reply was cut off: the context window is full"
    );
    // An incomplete call never runs.
    let script = std::fs::read_to_string(&sandbox.script).unwrap();
    std::fs::write(&sandbox.script, script.lines().nth(1).unwrap()).unwrap();
    let (output, _) = sandbox.run_json("go");
    assert_eq!(output.status.code(), Some(1));
    assert!(!sandbox.work.join("new.txt").exists());
}

#[test]
fn a_run_compacts_by_itself_and_says_so() {
    let long = "and so on ".repeat(3_000);
    let call = serde_json::json!({"events": [
        {"text": long},
        {"tool_call": {"id": "c1", "name": "ls", "arguments": {}}},
        {"usage": {"input": 80_000, "output": 1_000}}]});
    let summary = serde_json::json!({
        "expect": {"last_user_contains": "## Facts to keep", "tools": ["ls"]},
        "events": [{"text": "## Goal\nList it"}, {"usage": {"input": 1_000, "output": 10}}]});
    let last = serde_json::json!({
        "expect": {"messages": 1, "last_user_contains": "in the middle of the work"},
        "events": [{"text": "It has notes.txt."}]});
    let sandbox = Sandbox::new(&format!("{call}\n{summary}\n{last}\n"));
    let run = |args: &[&str]| {
        let mut command = sandbox.capy(args);
        let output = command.env("CAPY_TEST_LLM_WINDOW", "100000").output();
        let output = output.unwrap();
        let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
        let (stdout, stderr) = (text(output.stdout), text(output.stderr));
        assert_eq!(output.status.code(), Some(0), "{stdout}\n{stderr}");
        (stdout, stderr)
    };
    // It isn't a step of the task: two turns are enough
    let args = ["go", "--output-format", "stream-json", "--max-turns", "2"];
    let (stdout, _) = run(&args);
    let events: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let kinds: Vec<&str> = events.iter().filter_map(|e| e["type"].as_str()).collect();
    let expected = [
        "start",
        "sandbox",
        "request",
        "assistant",
        "tool_call",
        "tool_result",
        "compaction",
        "request",
        "assistant",
        "result",
    ];
    assert_eq!(kinds, expected);
    let compaction = &events[6];
    assert_eq!(compaction["trigger"], "auto");
    assert!(compaction["tokens_before"].as_u64().unwrap() >= 81_000);
    assert!(compaction["tokens_after"].as_u64().unwrap() < 40_000);
    let result = &events[9];
    assert_eq!(result["turns"], 2);
    // It costs something, though
    assert_eq!(result["usage"]["input"], 81_000);

    let (stdout, stderr) = run(&["go", "--verbose"]);
    assert_eq!(stdout, "It has notes.txt.\n");
    assert!(
        stderr.contains("capy: compacted the conversation: 81k → ~"),
        "{stderr}"
    );
}

#[test]
fn a_request_that_is_made_again_counts_once() {
    let refused =
        r#"{"error":{"status":400,"message":"prompt is too long: 9 tokens > 8 maximum"}}"#;
    let long = "and so on ".repeat(3_000);
    let call = serde_json::json!({"events": [
        {"text": long}, {"tool_call": {"id": "c1", "name": "ls", "arguments": {}}}]});
    let sandbox = Sandbox::new(&format!(
        "{call}\n{refused}\n{}\n{}\n",
        r#"{"expect":{"messages":1},"events":[{"text":"no summary"}]}"#,
        r#"{"expect":{"messages":1},"error":{"status":403,"message":"not allowed"}}"#,
    ));
    let (output, result) = sandbox.run_json("go");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(result["turns"], 2);
    let error = result["error"].as_str().unwrap();
    assert!(
        error.starts_with("This conversation is too long for scripted's context window, and compacting it failed: test returned 403"),
        "{error}"
    );
}

#[test]
fn a_failed_expectation_or_an_exhausted_script_fails_the_run() {
    // The model asks for a tool, but the script has no step for the request that carries its result
    let sandbox =
        Sandbox::new(r#"{"events":[{"tool_call":{"id":"c1","name":"ls","arguments":{}}}]}"#);
    let (output, result) = sandbox.run_json("go");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(result["is_error"], true);
    let error = result["error"].as_str().unwrap();
    assert!(
        error.contains("no step left for request 2 (the script has 1)"),
        "{error}"
    );

    let sandbox = Sandbox::new(r#"{"expect":{"last_user_text":"something else"}}"#);
    let (output, result) = sandbox.run_json("go");
    assert_eq!(output.status.code(), Some(1));
    let error = result["error"].as_str().unwrap();
    assert!(
        error.contains(
            "scripted request 1 (line 1): expected last user text \"something else\", got \"go\""
        ),
        "{error}"
    );
}

#[test]
fn a_busy_server_is_asked_again_and_stderr_says_so() {
    let busy = r#"{"error":{"status":529,"message":"Overloaded"}}"#;
    let sandbox = Sandbox::new(&format!(
        "{busy}\n{busy}\n{}",
        r#"{"events":[{"text":"hi"}]}"#
    ));
    let output = sandbox
        .capy(&["hi", "--output-format", "stream-json"])
        .env("CAPY_TEST_LLM_RETRY_MS", "1200")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let said = String::from_utf8(output.stderr).unwrap();
    // On a system without a sandbox that comes first
    let said: String = said
        .split_inclusive('\n')
        .filter(|line| !line.starts_with("capy: warning: No sandbox"))
        .collect();
    assert_eq!(
        said,
        "capy: test is overloaded; next try in 2 s (1 of 10)\n\
         capy: test is overloaded; next try in 2 s (2 of 10)\n"
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let types: Vec<_> = lines.iter().map(|line| line["type"].as_str()).collect();
    let expected = [
        "start",
        "sandbox",
        "request",
        "retry",
        "retry",
        "assistant",
        "result",
    ];
    assert_eq!(types, expected.map(Some));
    let retry = serde_json::json!({"type": "retry", "reason": "test is overloaded",
                                   "wait_ms": 1200, "attempt": 2, "of": 10});
    assert_eq!(lines[4], retry);
    assert_eq!(lines[6]["turns"], 1);

    let sandbox = Sandbox::new(&[busy; 11].join("\n"));
    let output = sandbox
        .capy(&["hi"])
        .env("CAPY_TEST_LLM_RETRY_MS", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    let last = "capy: test is overloaded, and 10 more tries didn't help (529: Overloaded)";
    assert_eq!(stderr.lines().last(), Some(last), "{stderr}");
}

#[test]
fn an_error_line_fails_the_request() {
    let sandbox = Sandbox::new(r#"{"error":{"status":403,"message":"not allowed"}}"#);
    let (output, result) = sandbox.run_json("hi");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(result["is_error"], true);
    assert_eq!(result["turns"], 1);
    let error = result["error"].as_str().unwrap();
    // Shown like http::send shows a real server's status
    assert_eq!(error, "test returned 403 Forbidden: not allowed");

    // Mid-stream: text arrives, then the connection fails
    let sandbox = Sandbox::new(
        r#"{"events":[{"text":"Half a"}],"error":{"message":"connection lost while reading the reply"}}"#,
    );
    let (output, result) = sandbox.run_json("hi");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("connection lost while reading the reply")
    );
}

#[test]
fn an_unreadable_script_is_a_clear_error() {
    let sandbox = Sandbox::new("{\"events\":[]}\n{oops}\n");
    let (output, result) = sandbox.run_json("hi");
    assert_eq!(output.status.code(), Some(1));
    let error = result["error"].as_str().unwrap();
    assert!(error.contains("CAPY_TEST_LLM_SCRIPT"), "{error}");
    assert!(error.contains("line 2"), "{error}");
}

#[test]
fn without_the_variable_the_model_does_not_exist() {
    let sandbox = Sandbox::new("");
    let output = sandbox
        .capy(&["hi", "-m", "test/scripted"])
        .env_remove("CAPY_TEST_LLM_SCRIPT")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown model `test/scripted`"), "{stderr}");
    assert!(!stderr.contains("valid models: test/"), "{stderr}");
}

#[test]
fn an_unknown_model_in_the_config_is_a_usage_error_unless_it_does_not_matter() {
    let sandbox = Sandbox::new(r#"{"events":[{"text":"Hi."}]}"#);
    sandbox.config("model = \"none/such\"\n");
    let run = |args: &[&str]| {
        // The scripted model takes the place of the config's
        let mut capy = sandbox.capy(args);
        let output = capy.env_remove("CAPY_TEST_LLM_SCRIPT").output().unwrap();
        (output.status.code(), stderr(&output))
    };
    let (code, said) = run(&["hi"]);
    let start = "capy: ~/.capy/config.toml: unknown model `none/such`; valid models: deepseek/";
    assert!(code == Some(2) && said.starts_with(start), "{said}");
    assert_eq!(said.lines().count(), 1, "{said}");
    // It goes on to the next problem
    let (code, said) = run(&["hi", "-m", "deepseek/deepseek-flash"]);
    assert!(code == Some(1) && said.contains("no API key"), "{said}");

    // A thread whose model is gone as well would use the config's
    let (output, _) = sandbox.run_json("hi");
    assert_eq!(output.status.code(), Some(0));
    let (code, said) = run(&["more", "-c"]);
    assert!(code == Some(2) && said.contains(start), "{said}");
    // One with a model of its own doesn't
    let journal = sandbox.threads().pop().unwrap().join("journal.jsonl");
    let text = std::fs::read_to_string(&journal).unwrap();
    assert!(text.contains("test/scripted"));
    std::fs::write(
        &journal,
        text.replace("test/scripted", "deepseek/deepseek-flash"),
    )
    .unwrap();
    let (code, said) = run(&["more", "-c"]);
    assert!(code == Some(1) && said.contains("no API key"), "{said}");
}

#[cfg(unix)]
#[test]
fn ctrl_c_during_a_long_pause_stops_the_run() {
    let sandbox =
        Sandbox::new(r#"{"events":[{"text":"Thinking it over"},{"pause_ms":60000},{"text":"!"}]}"#);
    let mut child = sandbox
        .capy(&["hi", "--output-format", "stream-json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Wait for the request to start, so the pause is what's running when the signal comes
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        assert!(stdout.read_line(&mut line).unwrap() > 0, "no request line");
        let started = line.contains(r#""type":"request""#);
        lines.push(line);
        if started {
            break;
        }
    }
    let start = Instant::now();
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let status = child.wait().unwrap();
    assert!(start.elapsed() < Duration::from_secs(20));
    assert_eq!(status.code(), Some(130));
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut stdout, &mut rest).unwrap();
    let last: Value = serde_json::from_str(rest.lines().last().unwrap()).unwrap();
    assert_eq!(last["type"], "result");
    assert_eq!(last["error"], "interrupted");
}

impl Sandbox {
    /// capy without -p (`capy threads …`), same clean environment
    fn bare(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_capy"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .current_dir(&self.work)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// Each process reads the script from its first line, so every run gets its own
    fn script(&self, script: &str) {
        std::fs::write(&self.script, script).unwrap();
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn headless_runs_are_threads_that_continue_and_list() {
    let sandbox = Sandbox::new(r#"{"expect":{"messages":1},"events":[{"text":"First answer."}]}"#);
    let (output, result) = sandbox.run_json("remember the number 7");
    assert!(output.status.success(), "{}", stderr(&output));
    let id = result["thread_id"]
        .as_str()
        .expect("a thread id")
        .to_string();
    let journal = sandbox
        .home
        .join(".capy/threads")
        .join(&id)
        .join("journal.jsonl");
    assert!(journal.is_file());

    // -c: the newest thread of this project, with its history sent again
    sandbox.script(r#"{"expect":{"messages":3,"last_user_text":"which number?"},"events":[{"text":"It was 7."}]}"#);
    let output = sandbox
        .capy(&["which number?", "-c", "--output-format", "json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let result: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(result["thread_id"], id.as_str());
    assert_eq!(result["result"], "It was 7.");
    // Only this run's turns are reported
    assert_eq!(result["turns"], 1);

    // --resume with a prefix of the id
    sandbox.script(r#"{"expect":{"messages":5},"events":[{"text":"Still 7."}]}"#);
    let short = &id[..13];
    let output = sandbox
        .capy(&["again", "--resume", short])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output).trim(), "Still 7.");

    // capy threads: the table and the JSON
    let output = sandbox.bare(&["threads"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let table = stdout(&output);
    let short_id: String = id.chars().filter(|c| *c != '-').take(12).collect();
    assert!(table.starts_with(&short_id), "{table}");
    assert!(
        table.contains("remember the number 7") && table.contains("test/scripted"),
        "{table}"
    );
    let output = sandbox.bare(&["threads", "--json"]);
    let rows: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(rows[0]["id"], id.as_str());
    assert_eq!(rows[0]["turns"], 3);
    assert_eq!(rows[0]["live"], false);
    assert_eq!(rows[0]["last_outcome"], "completed");

    // rm, then nothing is left
    let output = sandbox.bare(&["threads", "rm", &short_id]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!journal.exists());
    assert_eq!(
        stdout(&sandbox.bare(&["threads"])).trim(),
        "No threads in this project yet"
    );
}

#[test]
fn headless_thread_flags_are_checked() {
    let sandbox = Sandbox::new(r#"{"events":[{"text":"New."}]}"#);
    // -c without a thread starts a new one and says so
    let output = sandbox.capy(&["go", "-c"]).output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("no earlier thread in this project"),
        "{}",
        stderr(&output)
    );
    // -r needs an id with -p; an unknown one is a usage error
    let output = sandbox.capy(&["go", "-r"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("--resume needs a thread id with -p"));
    let output = sandbox
        .capy(&["go", "--resume", "ffffffff"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("no thread ffffffff"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn persist_false_keeps_no_thread() {
    let sandbox = Sandbox::new(r#"{"events":[{"text":"Not kept."}]}"#);
    std::fs::create_dir_all(sandbox.home.join(".capy")).unwrap();
    std::fs::write(
        sandbox.home.join(".capy/config.toml"),
        "[threads]\npersist = false\n",
    )
    .unwrap();
    let (output, result) = sandbox.run_json("hello");
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(result.get("thread_id").is_none(), "{result}");
    assert!(!sandbox.home.join(".capy/threads").exists());
    // Nothing of the thread: at most what the sandbox of some systems needs
    let run = std::fs::read_dir(sandbox.home.join(".capy/run"));
    for file in run.into_iter().flatten().flatten() {
        assert!(
            ["token", "closed"]
                .iter()
                .any(|name| file.file_name() == *name)
        );
    }
}

// ---------------------------------------------------------------------------------------------------------------
// However a run ends (docs/design/production.md, section 4)

/// Calls bash with a command that runs until it is killed
fn calls_bash(sleep: &str) -> String {
    let call = json!({"id": "c1", "name": "bash", "arguments": {"command": sleep}});
    json!({"events": [{"tool_call": call}]}).to_string()
}

/// The process that capy started for it, once it runs
fn command(sleep: &str) -> Pid {
    wait_for("the command", || is_asleep(sleep).then_some(()));
    leader(sleep).unwrap()
}

fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "waited too long for {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The first look for /undo goes on beside the reply. This git waits in it, as one in a large project would. It ends with
/// capy. After SIGKILL it can't, and the next capy works beside it
#[test]
fn a_run_that_ends_in_the_first_look_for_undo_does_the_next_one_no_harm() {
    for killed in [false, true] {
        let sandbox = Sandbox::new("");
        let (model, go) = (
            sandbox.dir.path().join("model"),
            sandbox.dir.path().join("go"),
        );
        let git = sandbox.dir.path().join("bin/git");
        let path = with_a_git_that_waits(&git, &go);
        let script = json!({"events": [{"wait_for_file": model}, {"text": "Hello."}]});
        std::fs::write(&sandbox.script, script.to_string()).unwrap();
        let mut first = sandbox.capy(&["go"]);
        let first = first.env("PATH", &path).stdout(Stdio::null());
        let mut first = first.spawn().unwrap();
        let id = wait_for("git", || {
            let mut threads = sandbox.threads().into_iter();
            let thread = threads.find(|thread| thread.join("undo/git/began").exists())?;
            Some(thread.file_name()?.to_str()?.to_string())
        });
        if killed {
            first.kill().unwrap();
            first.wait().unwrap();
        } else {
            std::fs::write(&model, "").unwrap();
            assert!(first.wait().unwrap().success());
            wait_for("the end of git", || {
                let all = Command::new("ps").args(["-A", "-o", "command="]).output();
                let all = String::from_utf8_lossy(&all.unwrap().stdout).into_owned();
                (!all.contains(git.to_str().unwrap())).then_some(())
            });
        }

        std::fs::write(&go, "").unwrap();
        let command = json!({"command": "echo x >> notes.txt"});
        let call = json!({"id": "c1", "name": "bash", "arguments": command});
        let script = [
            json!({"events": [{"tool_call": call}]}).to_string(),
            json!({"events": [{"text": "Done."}]}).to_string(),
        ];
        std::fs::write(&sandbox.script, script.join("\n")).unwrap();
        let mut next = sandbox.capy(&["go on", "--resume", &id, "--output-format", "json"]);
        let output = next.env("PATH", &path).output().unwrap();
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        let changes = json!({"files": 1, "added": 1, "removed": 0, "check": null});
        assert_eq!(result["changes"], changes, "killed: {killed}: {result}");
    }
}

/// Makes it, and gives back the PATH with it. Only what looks at the project waits, until there is a file `go`
fn with_a_git_that_waits(git: &Path, go: &Path) -> std::ffi::OsString {
    let dir = git.parent().unwrap();
    std::fs::create_dir(dir).unwrap();
    // It may write only into the store. Without the store it ends, so that a failed test leaves nothing. Apple's
    // /usr/bin/git complains that it can't keep a note of where the real one is, and capy closes that pipe
    let text = r#"#!/bin/sh
if [ -n "$GIT_INDEX_FILE" ] && [ ! -e 'GO' ]; then
    : > "$GIT_DIR/began"
    while [ ! -e 'GO' ] && [ -e "$GIT_DIR/began" ]; do sleep 0.05; done
fi
PATH="${PATH#*:}"
exec git "$@" 2>/dev/null
"#;
    std::fs::write(git, text.replace("GO", go.to_str().unwrap())).unwrap();
    std::fs::set_permissions(git, PermissionsExt::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&path));
    std::env::join_paths(dirs).unwrap()
}

fn pid(id: u32) -> Pid {
    Pid::from_raw(id.try_into().unwrap()).unwrap()
}

impl Sandbox {
    /// The process id that a script wrote into this file of the project
    fn pid_in(&self, file: &str) -> Pid {
        let id = wait_for(file, || {
            let text = std::fs::read_to_string(self.work.join(file)).ok()?;
            text.trim().parse().ok()
        });
        pid(id)
    }

    fn config(&self, text: &str) {
        std::fs::create_dir_all(self.home.join(".capy")).unwrap();
        std::fs::write(self.home.join(".capy/config.toml"), text).unwrap();
    }

    /// An MCP server that runs this script, and says which process it is
    fn mcp_server(&self, script: &str) {
        let file = self.home.join("server");
        let pid_file = self.work.join("server.pid");
        let script = format!("#!/bin/sh\necho $$ > '{}'\n{script}\n", pid_file.display());
        std::fs::write(&file, script).unwrap();
        self.config(&format!(
            "[mcp_servers.fake]\ncommand = \"/bin/sh\"\nargs = [\"{}\"]\n",
            file.display()
        ));
    }

    fn threads(&self) -> Vec<PathBuf> {
        let files = std::fs::read_dir(self.home.join(".capy/threads"));
        let files = files.into_iter().flatten();
        files.map(|file| file.unwrap().path()).collect()
    }
}

/// Answers, but goes on when it should stop
fn stubborn_server() -> String {
    let fake = Path::new(env!("CARGO_BIN_EXE_capy")).with_file_name("examples/fake_mcp_server");
    assert!(fake.is_file(), "cargo test builds {}", fake.display());
    format!("trap '' TERM\n'{}'\nsleep 600", fake.display())
}

fn piped(mut capy: Command) -> Child {
    let capy = capy.stdout(Stdio::piped()).stderr(Stdio::piped());
    capy.spawn().unwrap()
}

fn assert_killed(sleep: &str) {
    wait_for("the command to be gone", || {
        (!is_running(sleep)).then_some(())
    });
}

fn assert_gone(process: Pid) {
    // Whoever inherits it has to notice first
    wait_for("the process to be gone", || {
        test_kill_process(process).is_err().then_some(())
    });
}

/// The last line, which is the result of an interrupted run
fn assert_interrupted(stdout: &str) -> Value {
    let last = stdout.lines().last().unwrap_or_default();
    let result: Value = serde_json::from_str(last).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    assert_eq!(result["type"], "result");
    assert_eq!(result["error"], "interrupted");
    result
}

#[test]
fn a_signal_stops_the_command_and_the_result_comes_last() {
    for signal in [Signal::TERM, Signal::HUP, Signal::INT] {
        for format in ["json", "stream-json"] {
            let sleep = long_sleep();
            let sandbox = Sandbox::new(&calls_bash(&sleep));
            let child = piped(sandbox.capy(&["go", "--output-format", format]));
            let command = command(&sleep);
            // GNU timeout sends it twice: to the process, and to its group
            for _ in 0..2 {
                kill_process(pid(child.id()), signal).unwrap();
            }
            let output = child.wait_with_output().unwrap();
            assert_eq!(output.status.code(), Some(128 + signal.as_raw()));
            assert_eq!(stderr(&output).trim(), "capy: interrupted");
            let result = assert_interrupted(&stdout(&output));
            assert_eq!(result["tool_calls"], 1);
            assert!(result["thread_id"].is_string());
            // Not a moment later: capy has waited for it
            assert!(test_kill_process(command).is_err());
            assert_killed(&sleep);
        }
    }
}

#[test]
fn a_second_signal_ends_it_at_once_and_leaves_nothing_running() {
    let sleep = long_sleep();
    let sandbox = Sandbox::new(&calls_bash(&sleep));
    sandbox.mcp_server(&stubborn_server());
    let mut child = piped(sandbox.capy(&["go", "--output-format", "json"]));
    command(&sleep);
    let server = sandbox.pid_in("server.pid");
    kill_process(pid(child.id()), Signal::TERM).unwrap();
    let mut line = String::new();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    out.read_line(&mut line).unwrap();
    assert_interrupted(&line);
    // It gives the server time to stop by itself now
    assert!(test_kill_process(server).is_ok());
    kill_process(pid(child.id()), Signal::INT).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert_killed(&sleep);
    assert_gone(server);
}

#[test]
fn a_signal_stops_everything_when_nobody_reads_the_output_any_more() {
    let sleep = long_sleep();
    let sandbox = Sandbox::new(&calls_bash(&sleep));
    sandbox.mcp_server(&stubborn_server());
    let mut child = piped(sandbox.capy(&["go", "--output-format", "stream-json"]));
    command(&sleep);
    let server = sandbox.pid_in("server.pid");
    drop((child.stdout.take(), child.stderr.take()));
    kill_process(pid(child.id()), Signal::TERM).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(143));
    assert_killed(&sleep);
    assert_gone(server);
}

#[test]
fn a_signal_while_mcp_servers_connect_ends_the_run_without_a_thread() {
    let sandbox = Sandbox::new(&calls_bash("exit"));
    sandbox.mcp_server("sleep 600");
    let child = piped(sandbox.capy(&["go", "--output-format", "stream-json"]));
    let server = sandbox.pid_in("server.pid");
    kill_process(pid(child.id()), Signal::TERM).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(143));
    let result = assert_interrupted(&stdout(&output));
    assert!(result.get("thread_id").is_none(), "{result}");
    assert!(stdout(&output).starts_with(r#"{"type":"start""#));
    assert!(sandbox.threads().is_empty());
    assert_gone(server);
}

#[test]
fn with_nohup_a_run_survives_the_terminal() {
    let sandbox = Sandbox::new(r#"{"events":[{"wait_for_file":"go"},{"text":"Still here."}]}"#);
    let capy = sandbox.capy(&["go", "--output-format", "stream-json"]);
    let mut nohup = Command::new("sh");
    nohup.args(["-c", r#"trap '' HUP; exec "$@""#, "sh"]);
    nohup.arg(capy.get_program()).args(capy.get_args());
    nohup
        .env_clear()
        .current_dir(&sandbox.work)
        .stdin(Stdio::null());
    nohup.envs(
        capy.get_envs()
            .filter_map(|(name, value)| Some((name, value?))),
    );
    let mut child = piped(nohup);
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut until = |what: &str| {
        let found = lines.any(|line| line.unwrap().contains(what));
        assert!(found, "no {what}");
    };
    until(r#""type":"request""#);
    kill_process(pid(child.id()), Signal::HUP).unwrap();
    std::fs::write(sandbox.work.join("go"), "").unwrap();
    until("Still here.");
    assert_eq!(child.wait().unwrap().code(), Some(0));
}

#[test]
fn a_stdin_that_stays_open_is_told_and_then_read() {
    let sandbox = Sandbox::new(
        r#"{"expect":{"last_user_contains":"<stdin>\nthe log\n</stdin>"},"events":[{"text":"Read."}]}"#,
    );
    let start = |args: &[&str]| {
        let mut capy = sandbox.capy(args);
        capy.stdin(Stdio::piped());
        let mut child = piped(capy);
        let err = BufReader::new(child.stderr.take().unwrap());
        (child, err)
    };
    let hint = "capy: waiting for stdin to end; without input for the prompt use < /dev/null\n";
    let (mut child, mut err) = start(&["explain"]);
    let mut line = String::new();
    err.read_line(&mut line).unwrap();
    assert_eq!(line, hint);
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"the log\n").unwrap();
    drop(stdin);
    let mut rest = String::new();
    err.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "");
    let output = child.wait_with_output().unwrap();
    assert_eq!(stdout(&output), "Read.\n");

    // Nothing has started yet, so a signal just ends it
    let (mut child, mut err) = start(&["explain"]);
    err.read_line(&mut line).unwrap();
    kill_process(pid(child.id()), Signal::TERM).unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(15));
}

#[test]
fn a_missing_key_is_found_before_there_is_a_thread() {
    let sandbox = Sandbox::new(r#"{"events":[{"text":"One."}]}"#);
    let error = "no API key for deepseek/deepseek-flash. Set DEEPSEEK_API_KEY (from platform.deepseek.com/api_keys), \
                 then start capy again. A key can also be in ~/.capy/config.toml";
    let without_key = |args: &[&str]| {
        let mut capy = sandbox.capy(&["go", "-m", "deepseek/deepseek-flash"]);
        // Not where `ant` could be
        let output = capy.args(args).env("PATH", "/usr/bin:/bin").output();
        let output = output.unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(stderr(&output).trim(), format!("capy: {error}"), "{args:?}");
        stdout(&output)
    };
    assert_eq!(without_key(&[]), "");
    assert_eq!(without_key(&["--detach"]), "");
    for format in ["json", "stream-json"] {
        let out = without_key(&["--output-format", format]);
        let result: Value = serde_json::from_str(out.lines().last().unwrap()).unwrap();
        assert_eq!(result["error"], error);
        assert!(result.get("thread_id").is_none(), "{result}");
    }
    assert!(sandbox.threads().is_empty());

    // A thread that is there stays as it is
    let (_, result) = sandbox.run_json("one");
    let id = result["thread_id"].as_str().unwrap();
    let journal = sandbox.threads()[0].join("journal.jsonl");
    let before = std::fs::read_to_string(&journal).unwrap();
    let out = without_key(&["--resume", id, "--output-format", "json"]);
    let result: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        (&result["error"], &result["thread_id"]),
        (&json!(error), &json!(id))
    );
    assert_eq!(without_key(&["--resume", id, "--detach"]), "");
    assert_eq!(std::fs::read_to_string(&journal).unwrap(), before);

    // For Claude there may be a login, if there is an `ant`. Only a request can tell
    let claude = |path: &str| {
        let mut capy = sandbox.capy(&["go", "-m", "anthropic/claude-haiku-5-5"]);
        let output = capy.env("PATH", path).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        stderr(&output)
    };
    let error = claude("/usr/bin:/bin");
    assert!(error.contains("no API key for anthropic"), "{error}");
    assert_eq!(sandbox.threads().len(), 1);
    let bin = sandbox.home.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("ant"), "#!/bin/sh\nexit 1\n").unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(bin.join("ant"), mode).unwrap();
    let error = claude(&format!("{}:/usr/bin:/bin", bin.display()));
    let help = "no API key for anthropic/claude-haiku-5-5, and `ant` has no login. Run `ant auth login` and try again.";
    assert!(error.contains(help), "{error}");
    assert_eq!(sandbox.threads().len(), 2);
}

/// A pipe that hides a failure, a check of which nobody can tell, none, and some that change files themselves. And a run
/// that changes nothing
#[test]
fn the_result_has_what_changed_and_whether_a_check_ran() {
    let run = |command: &str| {
        let write = json!({"path": "new.txt", "content": "one\ntwo\n"});
        let call = |id: &str, name: &str, arguments: Value| {
            let call = json!({"id": id, "name": name, "arguments": arguments});
            json!({"events": [{"tool_call": call}]}).to_string()
        };
        let script = [
            call("c1", "write_file", write),
            call("c2", "bash", json!({"command": command})),
            json!({"events": [{"text": "All tests pass."}]}).to_string(),
        ];
        let sandbox = Sandbox::new(&script.join("\n"));
        std::fs::write(sandbox.work.join("test.sh"), "exit $1\n").unwrap();
        sandbox
    };
    let changes = |check: Value| json!({"files": 1, "added": 2, "removed": 0, "check": check});
    for (command, check) in [
        (
            "bash test.sh 3 | cat",
            json!({"command": "bash test.sh 3", "ok": false}),
        ),
        (
            "bash test.sh 3; echo",
            json!({"command": "bash test.sh 3", "ok": null}),
        ),
        ("cat new.txt", Value::Null),
    ] {
        let (_, result) = run(command).run_json("go");
        assert_eq!(result["changes"], changes(check), "{command}: {result}");
    }
    // A check that changes files itself still counts. It says so when they were there before it
    for (then, itself) in [("> cache", Value::Null), (">> notes.txt", json!(true))] {
        let (_, result) = run(&format!("bash test.sh 0 && echo x {then}")).run_json("go");
        let (files, check) = (&result["changes"]["files"], &result["changes"]["check"]);
        assert_eq!((files, &check["ok"]), (&json!(2), &json!(true)), "{result}");
        assert_eq!(check["changed_files"], itself, "{result}");
    }
    let output = run("bash test.sh 0")
        .capy(&["go", "--verbose"])
        .output()
        .unwrap();
    let progress = String::from_utf8_lossy(&output.stderr);
    let line = "1 file changed  +2 −0 · after the last change: bash test.sh 0 ✓\n";
    assert!(progress.ends_with(line), "{progress}");

    let sandbox = Sandbox::new(r#"{"events":[{"text":"Hello."}]}"#);
    let (_, result) = sandbox.run_json("hello");
    assert!(result.get("changes").is_none(), "{result}");
}

/// The line in which the model starts sub-agents with these titles, besides other calls
fn starts(titles: &[&str], other: Vec<Value>) -> String {
    let start = |title: &&str| {
        let arguments = json!({"title": title, "prompt": "Look"});
        json!({"tool_call": {"id": title, "name": "agent", "arguments": arguments}})
    };
    let mut events: Vec<Value> = titles.iter().map(start).collect();
    events.extend(other);
    json!({"events": events}).to_string()
}

/// Read lines until one has this in it
fn read_until(out: &mut impl BufRead, what: &str) -> String {
    let mut all = String::new();
    while !all.contains(what) {
        let more = out.read_line(&mut all).unwrap();
        assert!(more > 0, "no {what} in {all}");
    }
    all
}

#[test]
fn a_run_lasts_until_its_sub_agents_have_ended() {
    let sandbox = Sandbox::new("");
    let gate = sandbox.work.join("gate");
    let usage = json!({"usage": {"input": 1000, "output": 100}});
    let script = [
        starts(&["good", "bad"], vec![usage.clone()]),
        json!({"events": [{"text": "They look."}, usage]}).to_string(),
        json!({"agent": "good", "events": [{"wait_for_file": gate}, {"text": "It's in src."}, usage]}).to_string(),
        json!({"agent": "bad", "events": [{"wait_for_file": gate}, usage],
               "error": {"status": 401, "message": "no"}}).to_string(),
        json!({"expect": {"last_user_contains": "Its report:\nIt's in src."}, "events": [{"text": "In src."}]}).to_string(),
    ];
    let run = |format: &[&str]| {
        let _ = std::fs::remove_file(&gate);
        std::fs::write(&sandbox.script, script.join("\n")).unwrap();
        let mut args = vec!["where?"];
        args.extend(format);
        piped(sandbox.capy(&args))
    };

    let mut child = run(&["--output-format", "stream-json"]);
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut all = read_until(&mut out, "They look.");
    std::fs::write(&gate, "").unwrap();
    all.push_str(&read_until(&mut out, r#""type":"result""#));
    assert!(child.wait().unwrap().success(), "{all}");
    let lines: Vec<Value> = all
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let of_type = |name: &str| -> Vec<&Value> {
        let lines = lines.iter().filter(|line| line["type"] == name);
        lines.collect()
    };
    let started = json!({"type": "agent_started", "id": 1, "title": "good", "kind": "explore",
                         "model": "test/scripted"});
    assert_eq!(*of_type("agent_started")[0], started);
    let mut ended: Vec<Value> = of_type("agent_ended").into_iter().cloned().collect();
    ended.sort_by_key(|end| end["id"].as_u64());
    let counts = json!({"input": 1000, "output": 100, "cache_read": 0, "cache_write": 0});
    for (end, (title, state)) in ended
        .iter_mut()
        .zip([("good", "finished"), ("bad", "failed")])
    {
        assert_eq!(
            (&end["title"], &end["state"]),
            (&json!(title), &json!(state))
        );
        assert_eq!((&end["requests"], &end["usage"]), (&json!(1), &counts));
        assert_eq!(end["partial"], false);
        assert!(end["duration_ms"].is_u64());
    }
    assert!(ended[0].get("error").is_none());
    assert!(
        ended[1]["error"].as_str().unwrap().contains("401"),
        "{}",
        ended[1]
    );
    let result = lines.last().unwrap();
    assert_eq!(result["result"], "In src.");
    // Only the main agent's
    assert_eq!(
        (&result["turns"], &result["tool_calls"]),
        (&json!(3), &json!(2))
    );
    // Everybody's
    assert_eq!(
        (&result["agents"], &result["usage"]["input"]),
        (&json!(2), &json!(4000))
    );
    assert_eq!(result["cost_usd"], 0.0048);

    let mut child = run(&["--verbose"]);
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut all = read_until(&mut err, "→ agent bad");
    std::fs::write(&gate, "").unwrap();
    err.read_to_string(&mut all).unwrap();
    assert!(child.wait().unwrap().success(), "{all}");
    assert!(all.contains("\n  started · agent 1\n"), "{all}");
    // Seconds on a busy machine
    let line = |start: &str| all.lines().find(|line| line.starts_with(start));
    let good = line("capy: agent 1 finished after ").expect(&all);
    assert!(good.ends_with("s · 1.1k tokens: good"), "{all}");
    assert!(line("capy: agent 2 failed after ").is_some(), "{all}");
}

#[test]
fn what_ends_a_run_early_ends_its_sub_agents() {
    let never = json!({"agent": "x", "events": [{"usage": {"input": 7}}, {"wait_for_file": "/nowhere/capy"}]});
    let sleep = long_sleep();
    let bash = json!({"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": sleep}}});
    let looks = r#"{"events":[{"text":"It looks."}]}"#;
    let ended = |out: &str| {
        let ends = out
            .lines()
            .filter(|line| line.contains(r#""type":"agent_ended""#));
        let ends: Vec<Value> = ends
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(ends.len(), 1, "{out}");
        assert_eq!(ends[0]["state"], "stopped");
    };

    // A signal, while the main agent runs a command and while it waits
    for (script, waits) in [
        (format!("{}\n{never}", starts(&["x"], vec![bash])), false),
        (
            format!("{}\n{looks}\n{never}", starts(&["x"], vec![])),
            true,
        ),
    ] {
        let sandbox = Sandbox::new(&script);
        let mut child = piped(sandbox.capy(&["go", "--output-format", "stream-json"]));
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut all = match waits {
            true => read_until(&mut out, "It looks."),
            false => String::new(),
        };
        let command = (!waits).then(|| command(&sleep));
        kill_process(pid(child.id()), Signal::TERM).unwrap();
        out.read_to_string(&mut all).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(143));
        let result = assert_interrupted(&all);
        assert_eq!(result["agents"], 1);
        ended(&all);
        assert!(command.is_none_or(|command| test_kill_process(command).is_err()));
        assert_killed(&sleep);
    }

    let sandbox = Sandbox::new(&format!("{}\n{looks}\n{never}", starts(&["x"], vec![])));
    let output = sandbox
        .capy(&["go", "--max-turns", "2", "--output-format", "stream-json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let all = stdout(&output);
    ended(&all);
    let result: Value = serde_json::from_str(all.lines().last().unwrap()).unwrap();
    assert_eq!(result["error"], "stopped: reached --max-turns 2");
    assert_eq!(
        (&result["result"], &result["turns"]),
        (&json!("It looks."), &json!(2))
    );
}
