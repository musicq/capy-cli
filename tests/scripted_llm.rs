//! Run the real binary against the scripted test provider (CAPY_TEST_LLM_SCRIPT), with no network and no key.
//! Every run gets an empty HOME and workspace in a temporary directory, so nothing touches the real ~/.capy.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

struct Sandbox {
    _dir: tempfile::TempDir,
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
            _dir: dir,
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
