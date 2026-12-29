//! The thread daemon as a real process: `capy daemon` and `CAPY_DAEMON=1 capy -p` of the built binary, on the scripted
//! model, with raw JSON lines over the real socket. The protocol itself is tested in src/daemon/conn/tests.rs.
//!
//! Every test has its own CAPY_HOME and a cleared environment, so nothing touches the real ~/.capy. The homes are
//! directly under /tmp because a socket path has to be short. Tests wait for something to happen, never for time to
//! pass: a script's `wait_for_file` holds a reply until the test has seen what it wanted. Daemons that are still
//! there when a test ends, passed or failed, are killed.
#![cfg(unix)]

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[path = "shared/leftovers.rs"]
mod leftovers;
#[path = "shared/not_tested.rs"]
mod not_tested;
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "daemon/sandboxed.rs"]
mod sandboxed;
#[path = "daemon/upgrade.rs"]
mod upgrade;

/// Far more than anything here takes, also on a busy machine
const SOON: Duration = Duration::from_secs(60);

struct Sandbox {
    dir: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
    script: PathBuf,
}

impl Sandbox {
    fn new(script: &[Value]) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("cp")
            .tempdir_in("/tmp")
            .unwrap();
        let sandbox = Self {
            home: dir.path().join("h"),
            work: dir.path().join("work"),
            script: dir.path().join("script.jsonl"),
            dir,
        };
        fs::create_dir(&sandbox.work).unwrap();
        sandbox.script(script);
        sandbox
    }

    /// What the scripted model of processes started from now on says
    fn script(&self, lines: &[Value]) {
        let lines: Vec<String> = lines.iter().map(Value::to_string).collect();
        fs::write(&self.script, lines.join("\n")).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn capy(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_capy"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path("user"))
            .env("CAPY_HOME", &self.home)
            .env("CAPY_TEST_LLM_SCRIPT", &self.script)
            .current_dir(&self.work)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// `CAPY_DAEMON=1 capy -p …`
    fn print(&self, args: &[&str]) -> Command {
        let mut command = self.capy(&["-p"]);
        command.args(args).env("CAPY_DAEMON", "1");
        command
    }

    /// `capy daemon` itself, as a client starts it
    fn daemon(&self, id: &str, more: &[&str], env: &[(&str, &str)]) -> Daemon {
        let mut command = self.capy(&["daemon", "--thread", id]);
        command.args(more).envs(env.iter().copied());
        Daemon(command.spawn().unwrap())
    }

    /// A daemon for a new thread, listening
    fn new_daemon(&self, env: &[(&str, &str)]) -> (String, Daemon) {
        let id = uuid::Uuid::now_v7().to_string();
        let mut daemon = self.daemon(&id, &["--new"], env);
        daemon.ready();
        (id, daemon)
    }

    fn run_file(&self, id: &str, extension: &str) -> PathBuf {
        self.home.join("run").join(format!("{id}.{extension}"))
    }

    fn info(&self, id: &str) -> Option<Value> {
        serde_json::from_slice(&fs::read(self.run_file(id, "json")).ok()?).ok()
    }

    /// What clients have to show on some systems
    fn token(&self) -> Option<String> {
        fs::read_to_string(self.home.join("run/token")).ok()
    }

    fn connect(&self, id: &str) -> Raw {
        let socket = wait_for("the daemon's socket", || {
            let info = self.info(id)?;
            let socket = info["socket"].as_str().unwrap().to_string();
            UnixStream::connect(socket).ok()
        });
        Raw::new(socket, self.token())
    }

    /// Connect and read up to `synced`
    fn attach(&self, id: &str, hello: Value) -> (Raw, Value, Vec<Value>) {
        let mut raw = self.connect(id);
        let welcome = raw.hello(hello);
        assert_eq!(welcome["capy"], "welcome", "{welcome}");
        let replay = raw.event("synced");
        (raw, welcome, replay)
    }

    fn no_run_files(&self, id: &str) -> bool {
        !self.run_file(id, "json").exists() && !self.run_file(id, "sock").exists()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.home.join("logs/daemon.log")).unwrap_or_default()
    }

    /// Every seq once, in order, from the thread's first. Only the records for `/undo` are the journal's alone
    fn assert_complete(&self, lines: &[Value]) {
        let seqs: Vec<u64> = lines
            .iter()
            .filter_map(|line| line["seq"].as_u64())
            .collect();
        let id = data(lines, "thread_started")["id"].as_str().unwrap();
        let journal = self.home.join("threads").join(id).join("journal.jsonl");
        let journal = fs::read_to_string(journal).unwrap();
        let records = journal
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok());
        let events = records.filter(|record| record["type"] != "file_step");
        let events: Vec<u64> = events
            .filter_map(|record| record["seq"].as_u64())
            .filter(|seq| Some(seq) <= seqs.last())
            .collect();
        assert_eq!(seqs, events);
    }

    /// The only thread there is. Its folder comes a moment before its journal, and without that it is none yet
    fn thread(&self) -> String {
        wait_for("a thread", || {
            let entry = fs::read_dir(self.home.join("threads")).ok()?.next()?;
            let folder = entry.unwrap();
            let journal = fs::read_to_string(folder.path().join("journal.jsonl")).ok()?;
            journal
                .contains('\n')
                .then(|| folder.file_name().into_string().unwrap())
        })
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("--- daemon.log\n{}", self.log());
        }
        // Daemons the tested capy started, which this process has no handle on
        for entry in fs::read_dir(self.home.join("run")).into_iter().flatten() {
            let path = entry.unwrap().path();
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if path.extension().is_some_and(|ext| ext == "json")
                && let Some(pid) = self.info(id).and_then(|info| info["pid"].as_i64())
                // The file may be left over and the pid someone else's by now
                && command_line(pid).contains(id)
            {
                kill(pid, rustix::process::Signal::KILL);
                let start = Instant::now();
                while command_line(pid).contains(id) && start.elapsed() < SOON {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        leftovers::clear(&self.home, self.dir.path());
    }
}

fn command_line(pid: i64) -> String {
    let output = Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn kill(pid: i64, signal: rustix::process::Signal) {
    let pid = rustix::process::Pid::from_raw(pid.try_into().unwrap()).unwrap();
    let _ = rustix::process::kill_process(pid, signal);
}

fn wait_for<T>(what: &str, mut poll: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(start.elapsed() < SOON, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A process this test started; killed when dropped
struct Daemon(Child);

impl Daemon {
    /// Wait until it listens. It closes its stdout then, or says there why it can't start
    fn ready(&mut self) {
        let mut problem = String::new();
        let mut stdout = self.0.stdout.take().unwrap();
        stdout.read_to_string(&mut problem).unwrap();
        assert_eq!(problem, "");
    }

    fn pid(&self) -> i64 {
        self.0.id().into()
    }

    fn signal(&self, signal: rustix::process::Signal) {
        kill(self.pid(), signal);
    }

    /// Wait for its end; the exit code, None when a signal killed it
    fn ended(&mut self) -> Option<i32> {
        wait_for("the process to end", || self.0.try_wait().unwrap()).code()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A client that only knows JSON lines
struct Raw {
    reader: BufReader<UnixStream>,
    next_id: u64,
    /// Events that came before the reply to a request, still to be read
    early: VecDeque<Value>,
    /// From capy's folder, if this system needs one
    token: Option<String>,
}

impl Raw {
    fn new(socket: UnixStream, token: Option<String>) -> Self {
        socket.set_read_timeout(Some(SOON)).unwrap();
        socket.set_write_timeout(Some(SOON)).unwrap();
        Self {
            reader: BufReader::new(socket),
            next_id: 1,
            early: VecDeque::new(),
            token,
        }
    }

    fn line(&mut self, value: Value) {
        let line = format!("{value}\n");
        self.reader.get_mut().write_all(line.as_bytes()).unwrap();
    }

    /// The next line; None at the end of the connection, whole or in the middle of a line
    fn next(&mut self) -> Option<Value> {
        if let Some(early) = self.early.pop_front() {
            return Some(early);
        }
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(_) if line.ends_with('\n') => Some(serde_json::from_str(&line).unwrap()),
            Ok(_) => None,
            Err(e) if e.kind() == ErrorKind::ConnectionReset => None,
            Err(e) => panic!("no line in time: {e}"),
        }
    }

    /// Lines up to the first that matches, included
    fn until(&mut self, done: impl Fn(&Value) -> bool) -> Vec<Value> {
        let mut lines = Vec::new();
        loop {
            let Some(line) = self.next() else {
                panic!("the connection ended after {lines:#?}");
            };
            let last = done(&line);
            lines.push(line);
            if last {
                return lines;
            }
        }
    }

    fn event(&mut self, name: &str) -> Vec<Value> {
        self.until(|line| line["event"] == name)
    }

    fn hello(&mut self, more: Value) -> Value {
        let mut hello = json!({"capy": "hello", "protocol": {"min": 1, "max": 1},
            "client": {"kind": "tui", "version": "0.1.0"}, "capabilities": ["approvals"], "token": self.token});
        for (key, value) in more.as_object().unwrap() {
            hello[key] = value.clone();
        }
        self.line(hello);
        self.next().expect("an answer to hello")
    }

    /// Send a request; its result. The events before the reply are kept for `next`: how many of a turn's there are is
    /// up to the timing
    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.line(json!({"id": id, "method": method, "params": params}));
        let mut events = self.until(|line| line["id"] == id);
        let reply = events.pop().unwrap();
        self.early = events.into();
        assert_eq!(reply["error"], Value::Null, "{method}");
        reply["result"].clone()
    }

    /// Run a whole turn; its events
    fn turn(&mut self, text: &str) -> Vec<Value> {
        self.call("turn.send", json!({"text": text}));
        self.event("turn_ended")
    }
}

fn durable(lines: &[Value]) -> Vec<Value> {
    let durable = lines.iter().filter(|line| line["seq"].is_u64());
    durable.cloned().collect()
}

fn last_seq(lines: &[Value]) -> u64 {
    lines
        .iter()
        .filter_map(|line| line["seq"].as_u64())
        .next_back()
        .unwrap()
}

fn deltas(lines: &[Value]) -> String {
    let deltas = lines.iter().filter(|line| line["event"] == "text_delta");
    deltas
        .map(|line| line["data"]["text"].as_str().unwrap())
        .collect()
}

fn data<'a>(lines: &'a [Value], name: &str) -> &'a Value {
    let line = lines.iter().find(|line| line["event"] == name);
    &line.unwrap_or_else(|| panic!("no {name} in {lines:#?}"))["data"]
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn says(text: &str) -> Value {
    json!({"events": [{"text": text}]})
}

fn bash(command: &str) -> Value {
    json!({"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": command}}})
}

// ---------------------------------------------------------------------------------------------------------------
// Attaching

/// The environment a process was started with, as the system shows it to every other process of the user
fn environment_of(pid: u32) -> String {
    #[cfg(target_os = "linux")]
    let seen = fs::read(format!("/proc/{pid}/environ")).unwrap();
    // KERN_PROCARGS2. The sandbox of macOS doesn't hold this call back
    #[cfg(target_os = "macos")]
    let seen = Command::new("/usr/bin/perl")
        .arg("-e")
        .arg(
            "my $mib = pack('i3', 1, 49, $ARGV[0]); my $b = \"\\0\" x 1048576; my $n = pack('Q', length $b); \
             syscall(202, $mib, 3, $b, $n, 0, 0) == 0 or die $!; print substr($b, 0, unpack('Q', $n))",
        )
        .arg(pid.to_string())
        .output()
        .unwrap()
        .stdout;
    String::from_utf8_lossy(&seen).into_owned()
}

#[test]
fn other_processes_cant_read_capys_environment() {
    let sandbox = Sandbox::new(&[says("Done.")]);
    let (id, daemon) = sandbox.new_daemon(&[("PLANTED_TEST_KEY", "planted-0f3a")]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.turn("hello");
    let seen = environment_of(daemon.0.id());
    assert!(!seen.contains("planted-0f3a"), "{seen}");
    // The way to look works: this process doesn't hide anything
    assert!(environment_of(std::process::id()).contains("PATH="));
}

#[test]
fn clients_of_one_daemon_see_the_same_turn_and_a_new_daemon_replays_it() {
    let sandbox = Sandbox::new(&[
        json!({"events": [{"text": "Let me "}, {"text": "look."}, bash("echo from-the-tool")]}),
        json!({"expect": {"tool_result_contains": "from-the-tool"}, "events": [{"text": "Done."}]}),
    ]);
    let (id, mut daemon) = sandbox.new_daemon(&[]);
    let info = sandbox.info(&id).unwrap();
    assert_eq!(info["pid"], daemon.pid());
    assert_eq!(info["protocol"], json!({"min": 1, "max": 1}));
    assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));

    let (mut one, welcome, _) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["daemon"]["pid"], daemon.pid());
    let (mut two, ..) = sandbox.attach(&id, json!({}));
    let seen = one.turn("have a look");
    assert_eq!(two.event("turn_ended"), seen);
    sandbox.assert_complete(&seen);
    assert_eq!(deltas(&seen), "Let me look.Done.");
    assert_eq!(data(&seen, "thread_started")["id"], id.as_str());

    // A third that comes later gets the durable part of the same events
    let (_three, welcome, mut replay) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["thread"]["thread_id"], id.as_str());
    replay.pop();
    assert_eq!(replay, durable(&seen));

    two.call("daemon.shutdown", json!({}));
    let events = two.event("closing");
    assert_eq!(events[0]["data"]["reason"], "shutdown");
    assert_eq!(one.event("closing").len(), 1);
    assert_eq!(one.next(), None);
    assert_eq!(daemon.ended(), Some(0));
    assert!(sandbox.no_run_files(&id));

    // The next daemon reads the same from the journal
    let mut daemon = sandbox.daemon(&id, &[], &[]);
    daemon.ready();
    let (_raw, _, mut replay) = sandbox.attach(&id, json!({}));
    replay.pop();
    assert_eq!(replay, durable(&seen));
}

#[test]
fn a_killed_client_leaves_the_turn_running_and_reattaching_has_no_gaps() {
    let sandbox = Sandbox::new(&[]);
    let [halfway, finish] = [sandbox.path("halfway"), sandbox.path("finish")];
    sandbox.script(&[
        json!({"events": [{"text": "a "}, {"text": "tool."}, bash("echo hi")]}),
        json!({"events": [{"text": "one "}, {"text": "two "}, {"wait_for_file": halfway},
            {"text": "three "}, {"wait_for_file": finish}, {"text": "four"}]}),
    ]);
    // A real client, killed without a chance to say goodbye
    let mut client = Daemon(sandbox.print(&["count"]).spawn().unwrap());
    let id = sandbox.thread();
    let (mut watcher, _, mut first) = sandbox.attach(&id, json!({}));
    let streaming = |lines: &[Value]| {
        lines
            .last()
            .and_then(|line| line["data"]["turn"]["partial_text"].as_str())
            .unwrap_or_default()
            .to_string()
    };
    let mut text = streaming(&first);
    while !text.ends_with("two ") {
        let line = watcher.next().unwrap();
        if line["event"] == "request_started" {
            text.clear();
        }
        text += &deltas(std::slice::from_ref(&line));
        first.push(line);
    }
    client.signal(rustix::process::Signal::KILL);
    assert_eq!(client.ended(), None);
    // And this one goes away in the middle of the reply too
    drop(watcher);
    let last = last_seq(&first);
    fs::write(&halfway, "").unwrap();

    // Back: only what is new, then the reply so far, then the rest of it
    let hello = json!({"resume_after": last});
    let (mut back, welcome, replay) = sandbox.attach(&id, hello);
    assert_eq!(welcome["thread"]["state"], "running");
    assert_eq!(replay.len(), 1, "nothing durable happened: {replay:#?}");
    let partial = streaming(&replay);
    assert!(partial.starts_with("one two "), "{partial:?}");
    fs::write(&finish, "").unwrap();
    let rest = back.event("turn_ended");
    assert_eq!(partial + &deltas(&rest), "one two three four");
    assert_eq!(data(&rest, "reply")["text"], "one two three four");
    let mut whole = durable(&first);
    whole.extend(durable(&rest));
    sandbox.assert_complete(&whole);

    // The same as someone sees who wasn't there
    let (fresh, _, mut replay) = sandbox.attach(&id, json!({}));
    replay.pop();
    assert_eq!(replay, whole);

    // It was started for one `capy -p`, so it doesn't linger
    drop((back, fresh));
    wait_for("the daemon to leave", || {
        sandbox.no_run_files(&id).then_some(())
    });
}

#[test]
fn a_client_that_stops_reading_is_dropped_and_resumes() {
    // Far more than a socket holds
    let text = "x".repeat(4000);
    let mut events: Vec<Value> = (0..500).map(|_| json!({"text": text})).collect();
    events.push(bash("echo hi"));
    let sandbox = Sandbox::new(&[json!({"events": events}), says("Done.")]);
    let (id, _daemon) = sandbox.new_daemon(&[("CAPY_DAEMON_WRITE_MS", "2000")]);
    let (mut slow, ..) = sandbox.attach(&id, json!({}));
    let (mut quick, ..) = sandbox.attach(&id, json!({}));
    let all = quick.turn("a lot");
    sandbox.assert_complete(&all);
    // The other one waits for nobody
    wait_for("the slow client to be dropped", || {
        let status = quick.call("daemon.status", json!({}));
        (status["clients"] == 1).then_some(())
    });
    // It still finds the start of the turn, then the connection ends
    let got: Vec<Value> = std::iter::from_fn(|| slow.next())
        .filter(|line| line["event"] != "closing")
        .collect();
    assert!(got.len() < all.len());
    assert_eq!(got, all[..got.len()]);
    let (_raw, _, mut rest) = sandbox.attach(&id, json!({"resume_after": last_seq(&got)}));
    rest.pop();
    let mut whole = durable(&got);
    whole.extend(rest);
    assert_eq!(whole, durable(&all));
}

// ---------------------------------------------------------------------------------------------------------------
// The files

#[test]
fn the_socket_and_everything_around_it_is_private() {
    let sandbox = Sandbox::new(&[says("Hi.")]);
    let (id, _daemon) = sandbox.new_daemon(&[]);
    let socket = sandbox.run_file(&id, "sock");
    assert!(fs::metadata(&socket).unwrap().file_type().is_socket());
    assert_eq!(mode(&socket), 0o600);
    assert_eq!(mode(&sandbox.run_file(&id, "json")), 0o600);
    assert_eq!(mode(&sandbox.home.join("run")), 0o700);
    assert_eq!(mode(&sandbox.home.join("logs")), 0o700);
    assert_eq!(mode(&sandbox.home.join("logs/daemon.log")), 0o600);
    // This user's own process passes the peer check
    sandbox.attach(&id, json!({}));
}

#[test]
fn a_long_home_uses_the_fallback_directory_only_if_it_is_private() {
    let mut sandbox = Sandbox::new(&[says("Hi.")]);
    sandbox.home = sandbox.path(&"deep".repeat(25));
    let runtime = sandbox.path("rt");
    fs::create_dir(&runtime).unwrap();
    let env = [("XDG_RUNTIME_DIR", runtime.to_str().unwrap())];
    let (id, mut daemon) = sandbox.new_daemon(&env);
    let info = sandbox.info(&id).unwrap();
    let socket = PathBuf::from(info["socket"].as_str().unwrap());
    assert_eq!(socket, runtime.join("capy").join(format!("{id}.sock")));
    assert_eq!((mode(&runtime.join("capy")), mode(&socket)), (0o700, 0o600));
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.call("daemon.shutdown", json!({}));
    assert_eq!(daemon.ended(), Some(0));
    assert!(!socket.exists());

    // Opened up by someone: no socket there
    fs::set_permissions(runtime.join("capy"), fs::Permissions::from_mode(0o755)).unwrap();
    let output = sandbox.print(&["hi"]).envs(env).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains(runtime.join("capy").to_str().unwrap()),
        "{}",
        stderr(&output)
    );
}

#[test]
fn what_a_killed_daemon_left_is_cleared() {
    let sandbox = Sandbox::new(&[says("One.")]);
    let mut ids = Vec::new();
    for _ in 0..2 {
        let (id, mut daemon) = sandbox.new_daemon(&[]);
        let (mut raw, ..) = sandbox.attach(&id, json!({}));
        raw.turn("one");
        daemon.signal(rustix::process::Signal::KILL);
        assert_eq!(daemon.ended(), None);
        assert_eq!(raw.next(), None);
        assert!(!sandbox.no_run_files(&id), "kill -9 cleans up nothing");
        ids.push(id);
    }
    // A client isn't put off by them: it starts a new daemon for the thread
    sandbox.script(&[json!({"expect": {"messages": 3}, "events": [{"text": "Two."}]})]);
    let output = sandbox.print(&["--resume", &ids[0], "two"]).output();
    let output = output.unwrap();
    assert_eq!(stdout(&output).trim(), "Two.", "{}", stderr(&output));
    // Which also swept up after the other thread's
    assert!(sandbox.no_run_files(&ids[1]));
}

// ---------------------------------------------------------------------------------------------------------------
// One owner

#[test]
fn of_many_daemons_for_one_thread_one_stays() {
    let sandbox = Sandbox::new(&[says("Hi.")]);
    let id = uuid::Uuid::now_v7().to_string();
    let mut daemons: Vec<Daemon> = (0..6)
        .map(|_| sandbox.daemon(&id, &["--new"], &[]))
        .collect();
    let (mut raw, welcome, _) = sandbox.attach(&id, json!({}));
    let winner = welcome["daemon"]["pid"].as_i64().unwrap();
    for daemon in daemons.iter_mut().filter(|daemon| daemon.pid() != winner) {
        assert_eq!(daemon.ended(), Some(75));
    }
    // The losers left the winner's files alone
    assert_eq!(sandbox.info(&id).unwrap()["pid"], winner);
    assert_eq!(deltas(&raw.turn("hi")), "Hi.");
    sandbox.attach(&id, json!({}));
}

#[test]
fn two_clients_that_start_a_daemon_at_once_share_one() {
    let sandbox = Sandbox::new(&[says("One.")]);
    let output = sandbox.print(&["one"]).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let id = sandbox.thread();
    wait_for("its daemon to leave", || {
        sandbox.no_run_files(&id).then_some(())
    });

    let gate = sandbox.path("go");
    sandbox.script(&[json!({"events": [{"wait_for_file": gate}, {"text": "Two."}]})]);
    let mut clients: Vec<Daemon> = (0..2)
        .map(|_| Daemon(sandbox.print(&["-c", "two"]).spawn().unwrap()))
        .collect();
    // Both reach the same daemon, so the later one finds it busy. With two there would be two answers, or a
    // complaint about the lock
    let busy = wait_for("one of them to be turned away", || {
        let ended = |client: &mut Daemon| client.0.try_wait().unwrap().is_some();
        clients.iter_mut().position(ended)
    });
    let finish = |mut client: Daemon| {
        let (mut out, mut err) = (String::new(), String::new());
        let (stdout, stderr) = (client.0.stdout.take(), client.0.stderr.take());
        stdout.unwrap().read_to_string(&mut out).unwrap();
        stderr.unwrap().read_to_string(&mut err).unwrap();
        (client.ended(), out, err)
    };
    let (code, _, err) = finish(clients.remove(busy));
    assert_eq!(code, Some(1));
    assert!(err.contains("Wait until this reply finishes"), "{err}");
    fs::write(&gate, "").unwrap();
    let (code, out, err) = finish(clients.remove(0));
    assert_eq!((code, out.trim()), (Some(0), "Two."), "{err}");
}

#[test]
fn a_thread_in_use_without_a_daemon_is_refused_and_the_other_way_round() {
    let sandbox = Sandbox::new(&[]);
    let gate = sandbox.path("go");
    sandbox.script(&[json!({"events": [{"wait_for_file": gate}, {"text": "Mine."}]})]);
    let alone = |args: &[&str]| {
        let mut command = sandbox.capy(args);
        command.env("CAPY_NO_DAEMON", "1");
        command
    };
    let mut embedded = Daemon(alone(&["-p", "hold it"]).spawn().unwrap());
    let id = sandbox.thread();
    let output = sandbox.print(&["--resume", &id, "hi"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains("in use by another capy process"), "{err}");
    fs::write(&gate, "").unwrap();
    assert_eq!(embedded.ended(), Some(0));
    // With CAPY_NO_DAEMON there is no trace of a daemon, except the log of the one that was refused
    assert!(sandbox.no_run_files(&id));

    let mut daemon = sandbox.daemon(&id, &[], &[]);
    daemon.ready();
    let output = alone(&["-p", "--resume", &id, "hi"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains("in use by another capy process"), "{err}");
}

// ---------------------------------------------------------------------------------------------------------------
// Its end

#[test]
fn an_idle_daemon_lingers_and_exits() {
    let sandbox = Sandbox::new(&[says("Hi.")]);
    let (id, mut daemon) = sandbox.new_daemon(&[("CAPY_DAEMON_LINGER_MS", "300")]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.turn("hi");
    // Not while someone is attached
    std::thread::sleep(Duration::from_millis(600));
    raw.call("ping", json!({}));
    let left = Instant::now();
    drop(raw);
    assert_eq!(daemon.ended(), Some(0));
    assert!(left.elapsed() >= Duration::from_millis(300));
    assert!(sandbox.no_run_files(&id));
    assert!(sandbox.home.join("threads").join(&id).is_dir());
    assert!(
        sandbox.log().contains("exiting: idle with no client"),
        "{}",
        sandbox.log()
    );
}

#[test]
fn doctor_counts_the_processes_and_leaves_them_alone() {
    let sandbox = Sandbox::new(&[says("Hi.")]);
    let (id, _daemon) = sandbox.new_daemon(&[]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    let (before, log) = (sandbox.info(&id), sandbox.log());
    let output = sandbox.capy(&["doctor"]).output().unwrap();
    let page = stdout(&output);
    let line = page.lines().find(|line| line.contains("processes"));
    let version = env!("CARGO_PKG_VERSION");
    let expected = format!("1 in the background, capy {version}");
    assert!(
        line.is_some_and(|line| line.starts_with('✓') && line.ends_with(&expected)),
        "{page}"
    );
    // Git may take longer than doctor waits when the machine is busy
    let silent = |line: &str| line.contains("doesn't answer") && !line.contains(" git ");
    assert!(!page.lines().any(silent), "{page}");
    // The process noticed nothing, and its client is still there
    assert_eq!(sandbox.info(&id), before);
    assert_eq!(sandbox.log(), log);
    raw.turn("hi");
}

/// A bash call that returns at once
fn in_background(command: &str) -> Value {
    json!({"tool_call": {"id": "c1", "name": "bash",
        "arguments": {"command": command, "background": true}}})
}

/// Whether a process has this in its command line. Not for checking that something runs: see [`asleep`]
fn running(marker: &str) -> bool {
    any_command(|command| command.contains(marker))
}

/// Whether this `sleep …` itself runs, not only the bash that is to start it: in the moment a process becomes another
/// program, Linux shows it without a command line
fn asleep(sleep: &str) -> bool {
    any_command(|command| command == sleep)
}

fn any_command(is_it: impl Fn(&str) -> bool) -> bool {
    let output = Command::new("ps")
        .args(["-axo", "stat=,command="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().split_once(' '))
        .any(|(state, command)| !state.starts_with('Z') && is_it(command.trim_start()))
}

#[test]
fn a_daemon_stays_for_a_background_task_and_deals_with_its_end() {
    let sandbox = Sandbox::new(&[]);
    let gate = sandbox.path("gate");
    let wait = format!(
        "until [ -e {} ]; do sleep 0.02; done; echo done",
        gate.display()
    );
    sandbox.script(&[
        json!({"events": [in_background(&wait)]}),
        says("It runs."),
        json!({"expect": {"last_user_contains": "Background task 1 finished with exit code 0"},
               "events": [{"text": "It's done."}]}),
    ]);
    let (id, mut daemon) = sandbox.new_daemon(&[("CAPY_DAEMON_LINGER_MS", "300")]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.turn("start it");
    let status = raw.call("daemon.status", json!({}));
    assert_eq!(
        (&status["state"], &status["tasks"]),
        (&json!("idle"), &json!(1))
    );
    drop(raw);
    std::thread::sleep(Duration::from_millis(1000));
    // Still there. Its file follows a little later on a busy machine
    wait_for("the state", || {
        let info = sandbox.info(&id).unwrap();
        (info["state"] == "idle" && info["tasks"] == 1).then_some(())
    });
    let threads = sandbox.capy(&["threads"]).output().unwrap();
    let threads = String::from_utf8_lossy(&threads.stdout).into_owned();
    assert!(threads.contains("idle · 1 task running"), "{threads}");
    // Another client finds the task
    let (raw, welcome, _) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["thread"]["tasks"][0]["state"], "running");
    drop(raw);
    fs::write(&gate, "").unwrap();
    // Nobody is there: the reply is made all the same, and then the daemon goes
    assert_eq!(daemon.ended(), Some(0));
    let mut daemon = sandbox.daemon(&id, &[], &[]);
    daemon.ready();
    let (_raw, welcome, replay) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["thread"]["tasks"][0]["state"], "finished");
    let end = data(&replay, "task_ended");
    assert_eq!(
        (&end["task"]["exit_code"], &end["task"]["tail"]),
        (&json!(0), &json!("done"))
    );
    let last = replay.iter().rfind(|line| line["event"] == "turn_ended");
    assert_eq!(
        last.unwrap()["data"],
        json!({"turn": 2, "outcome": "completed", "error": null})
    );
}

#[test]
fn stopping_a_thread_stops_its_tasks_and_a_killed_daemon_leaves_them_alone() {
    let sleep = format!("sleep 8{:07}.5", std::process::id());
    let sandbox = Sandbox::new(&[
        json!({"events": [in_background(&format!("{sleep} | cat"))]}),
        says("It runs."),
    ]);
    let (id, mut daemon) = sandbox.new_daemon(&[]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.turn("start it");
    wait_for("the command", || asleep(&sleep).then_some(()));
    let output = sandbox.capy(&["threads", "stop", &id]).output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        data(&raw.event("closing"), "task_ended")["task"]["stopped_by"],
        "quit"
    );
    assert_eq!(daemon.ended(), Some(0));
    assert!(!running(&sleep));

    let (id, mut daemon) = sandbox.new_daemon(&[]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.turn("start it");
    wait_for("the command", || asleep(&sleep).then_some(()));
    daemon.signal(rustix::process::Signal::KILL);
    daemon.ended();
    let mut daemon = sandbox.daemon(&id, &[], &[]);
    daemon.ready();
    let (raw, welcome, _) = sandbox.attach(&id, json!({}));
    let task = &welcome["thread"]["tasks"][0];
    assert_eq!(
        (&task["state"], &task["id"]),
        (&json!("unknown"), &json!(1))
    );
    drop(raw);
    daemon.signal(rustix::process::Signal::TERM);
    daemon.ended();
    // It may be the user's by now for all capy knows
    assert!(asleep(&sleep));
    let _ = Command::new("pkill").args(["-f", &sleep]).status();
}

#[test]
fn a_daemon_with_nothing_to_keep_does_not_linger() {
    let sandbox = Sandbox::new(&[]);
    // The default linger time is 10 minutes, but nothing was said
    let (id, mut daemon) = sandbox.new_daemon(&[]);
    drop(sandbox.attach(&id, json!({})));
    assert_eq!(daemon.ended(), Some(0));
    assert!(sandbox.no_run_files(&id));
    assert!(!sandbox.home.join("threads").join(&id).exists());
    // And the one that started it never came
    let (id, mut daemon) = sandbox.new_daemon(&[("CAPY_DAEMON_FIRST_CLIENT_MS", "100")]);
    assert_eq!(daemon.ended(), Some(0));
    assert!(sandbox.no_run_files(&id));
}

#[test]
fn sigterm_ends_the_turn_and_cleans_up() {
    let sandbox = Sandbox::new(&[]);
    let never = sandbox.path("never");
    sandbox.script(&[json!({"events": [{"text": "Well"}, {"wait_for_file": never}]})]);
    let (id, mut daemon) = sandbox.new_daemon(&[]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.call("turn.send", json!({"text": "hi"}));
    raw.event("text_delta");
    // Closing the terminal or Ctrl+C in it is nothing to a daemon
    daemon.signal(rustix::process::Signal::HUP);
    daemon.signal(rustix::process::Signal::INT);
    raw.call("ping", json!({}));
    daemon.signal(rustix::process::Signal::TERM);
    let end = raw.event("closing");
    assert_eq!(data(&end, "turn_ended")["outcome"], "interrupted");
    assert_eq!(data(&end, "closing")["reason"], "shutdown");
    assert_eq!(raw.next(), None);
    assert_eq!(daemon.ended(), Some(0));
    assert!(sandbox.no_run_files(&id));

    let mut daemon = sandbox.daemon(&id, &[], &[]);
    daemon.ready();
    let (_raw, welcome, replay) = sandbox.attach(&id, json!({}));
    assert_eq!(welcome["thread"]["state"], "idle");
    assert_eq!(data(&replay, "turn_ended")["outcome"], "interrupted");
}

#[test]
fn an_approval_waits_for_a_client_and_is_denied_when_none_comes() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[json!({"events": [bash("rm -rf nothing-here")]})]);
    let (id, _daemon) = sandbox.new_daemon(&[("CAPY_DAEMON_APPROVAL_MS", "200")]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.call("turn.send", json!({"text": "clean up"}));
    raw.event("approval_requested");
    // Someone who could answer is there: it waits as long as they like
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(raw.call("daemon.status", json!({}))["state"], "approval");
    drop(raw);
    // Not by the run file: it is written a moment later, and says "idle" before the turn as well
    wait_for("the turn to end", || {
        sandbox.log().contains("turn 1 ended").then_some(())
    });
    let (_raw, _, replay) = sandbox.attach(&id, json!({}));
    let resolved = data(&replay, "approval_resolved");
    assert_eq!(
        (&resolved["allowed"], &resolved["by"]),
        (&json!(false), &json!("policy"))
    );
}

// ---------------------------------------------------------------------------------------------------------------
// capy -p

#[test]
fn print_mode_says_the_same_with_and_without_a_daemon() {
    let sandbox = Sandbox::new(&[
        json!({"events": [{"text": "Looking."}, bash("echo hi"), {"usage": {"input": 7, "output": 3}}]}),
        says("Done."),
    ]);
    let result = |mut command: Command| {
        let output = command
            .args(["look", "--output-format", "json"])
            .output()
            .unwrap();
        let mut result: Value = serde_json::from_str(&stdout(&output))
            .unwrap_or_else(|e| panic!("{e}: {}{}", stdout(&output), stderr(&output)));
        assert_eq!(output.status.code(), Some(0), "{result}");
        let id = result["session_id"].as_str().map(str::to_string);
        for own in ["session_id", "thread_id", "duration_ms"] {
            result.as_object_mut().unwrap().remove(own);
        }
        (result, id)
    };
    let (embedded, _) = result(sandbox.capy(&["-p"]));
    // It served its own socket, and left nothing of that
    assert!(!sandbox.home.join("logs").exists());
    let files = fs::read_dir(sandbox.home.join("run")).into_iter().flatten();
    for file in files {
        let path = file.unwrap().path();
        assert!(
            // The last two are for the sandbox of some systems
            path.extension().is_some_and(|ext| ext == "lock")
                || ["token", "closed"].iter().any(|name| path.ends_with(name)),
            "{path:?}"
        );
    }
    let (daemon, _) = result(sandbox.print(&[]));
    assert_eq!(daemon, embedded);
    assert_eq!(daemon["result"], "Done.");
}

#[test]
fn a_run_waits_for_its_sub_agents_in_another_process_too() {
    let sandbox = Sandbox::new(&[]);
    let gate = sandbox.path("gate");
    let start = json!({"id": "a1", "name": "agent", "arguments": {"title": "x", "prompt": "Look"}});
    sandbox.script(&[
        says("One."),
        json!({"events": [{"tool_call": start}]}),
        says("It looks."),
        json!({"agent": "x", "events": [{"wait_for_file": gate}, {"text": "Here."}, {"usage": {"input": 7}}]}),
        json!({"expect": {"last_user_contains": "Its report:\nHere."}, "events": [{"text": "Two."}]}),
    ]);
    // Somebody has the thread open, whose own sub-agents would start a turn when they end
    let (id, _daemon) = sandbox.new_daemon(&[]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.turn("one");
    let run = sandbox
        .print(&["-c", "two", "--output-format", "json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    raw.until(|line| line["event"] == "reply" && line["data"]["text"] == "It looks.");
    fs::write(&gate, "").unwrap();
    let output = run.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let result: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(
        (&result["result"], &result["turns"]),
        (&json!("Two."), &json!(3))
    );
    assert_eq!(
        (&result["agents"], &result["usage"]["input"]),
        (&json!(1), &json!(7))
    );
    assert_eq!(data(&raw.event("turn_ended"), "turn_ended")["turn"], 2);
}

#[test]
fn print_mode_joins_a_lingering_daemon_and_leaves_it() {
    let sandbox = Sandbox::new(&[says("One."), says("Two.")]);
    let (id, daemon) = sandbox.new_daemon(&[]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.turn("one");
    let output = sandbox.print(&["-c", "two"]).output().unwrap();
    assert_eq!(stdout(&output).trim(), "Two.", "{}", stderr(&output));
    let seen = raw.event("turn_ended");
    assert_eq!(data(&seen, "user_message")["shown"], "two");
    raw.call("ping", json!({}));
    assert_eq!(sandbox.info(&id).unwrap()["pid"], daemon.pid());
}

#[test]
fn a_signal_to_a_run_in_another_process_cancels_its_turn_there() {
    let sandbox = Sandbox::new(&[
        says("One."),
        json!({"events": [bash("echo $$ > command.pid; sleep 600")]}),
        says("Three."),
    ]);
    let (id, daemon) = sandbox.new_daemon(&[]);
    let (mut raw, ..) = sandbox.attach(&id, json!({}));
    raw.turn("one");
    let run = sandbox
        .print(&["-c", "two", "--output-format", "json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let file = sandbox.work.join("command.pid");
    let command: i64 = wait_for("the command", || {
        fs::read_to_string(&file).ok()?.trim().parse().ok()
    });
    kill(run.id().into(), rustix::process::Signal::TERM);
    let output = run.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(143), "{}", stderr(&output));
    let result: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(result["error"], "interrupted");
    assert_eq!(result["thread_id"], id);
    let seen = raw.event("turn_ended");
    assert_eq!(data(&seen, "turn_ended")["outcome"], "cancelled");
    // It has been killed, and the system may still be clearing it away
    wait_for("the command to be gone", || {
        command_line(command).trim().is_empty().then_some(())
    });
    // The process belongs to somebody else and goes on
    assert_eq!(sandbox.info(&id).unwrap()["pid"], daemon.pid());
    raw.turn("three");
}

#[test]
fn why_a_daemon_cannot_start_reaches_the_user() {
    let sandbox = Sandbox::new(&[says("One.")]);
    let output = sandbox.print(&["one"]).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let id = sandbox.thread();
    wait_for("its daemon to leave", || {
        sandbox.no_run_files(&id).then_some(())
    });
    let journal = sandbox.home.join("threads").join(&id).join("journal.jsonl");
    let text = fs::read_to_string(&journal).unwrap();
    fs::write(&journal, format!("{{oops\n{text}")).unwrap();
    let output = sandbox.print(&["-c", "two"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains("is damaged"), "{err}");
    assert!(sandbox.no_run_files(&id));
}
