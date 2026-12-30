//! capy as users run it: the TUI in a pseudo-terminal and `capy -p`, both as clients of background processes, and the
//! commands around them (`attach`, `threads`, `threads stop`). The built binary on the scripted model; the daemon by
//! itself is tested in tests/daemon.rs.
//!
//! The rules are those of tests/daemon.rs: every test has its own CAPY_HOME directly under /tmp and a cleared
//! environment, waits for something to happen and never for time to pass, and kills the daemons it leaves behind.
#![cfg(unix)]

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::process::Signal;
use rustix::pty::{grantpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};
use serde_json::{Value, json};

#[path = "thin_client/attention.rs"]
mod attention;
#[path = "thin_client/config.rs"]
mod config;
#[path = "thin_client/first_message.rs"]
mod first_message;
#[path = "thin_client/first_start.rs"]
mod first_start;
#[path = "thin_client/given_back.rs"]
mod given_back;
#[path = "thin_client/input_box.rs"]
mod input_box;
#[path = "shared/leftovers.rs"]
mod leftovers;
#[path = "shared/processes.rs"]
mod processes;

/// Far more than anything here takes, also on a busy machine
const SOON: Duration = Duration::from_secs(25);
const ROWS: u16 = 34;
const COLUMNS: u16 = 110;

struct Sandbox {
    dir: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
}

impl Sandbox {
    fn new(script: &[Value]) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("ct")
            .tempdir_in("/tmp")
            .unwrap();
        let root = dir.path().canonicalize().unwrap();
        let sandbox = Self {
            home: root.join("h"),
            work: root.join("work"),
            dir,
        };
        fs::create_dir(&sandbox.work).unwrap();
        sandbox.script(script);
        sandbox
    }

    /// What the scripted model of processes started from now on says
    fn script(&self, lines: &[Value]) {
        let lines: Vec<String> = lines.iter().map(Value::to_string).collect();
        fs::write(self.path("script.jsonl"), lines.join("\n")).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn open(&self, gate: &str) {
        fs::write(self.path(gate), "").unwrap();
    }

    fn capy(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_capy"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("TERM", "xterm-256color")
            .env("HOME", self.path("user"))
            .env("CAPY_HOME", &self.home)
            .env("CAPY_TEST_LLM_SCRIPT", self.path("script.jsonl"))
            // The first run of a new executable can take macOS seconds
            .env("CAPY_DAEMON_PREFLIGHT_MS", "60000")
            .current_dir(&self.work)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Run to the end; stdout of a success
    fn run(&self, args: &[&str]) -> String {
        let output = self.capy(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        String::from_utf8(output.stdout).unwrap()
    }

    /// The TUI, once it has drawn its first screen
    fn tui(&self, args: &[&str]) -> Tui {
        let mut tui = Tui::start(self.capy(args));
        tui.shows("switch model");
        tui
    }

    /// The only thread there is, once its first message has made it one. Its folder comes a moment before
    /// its journal, and without that it is none yet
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

    /// What quitting says about a thread that can be continued
    fn to_continue(&self, id: &str) -> String {
        format!("To continue this thread:  {}", self.command(id))
    }

    /// The same while its background process goes on with something
    fn to_go_back(&self, id: &str) -> String {
        format!(
            "This thread is still running in the background.\nTo go back to it:  {}",
            self.command(id)
        )
    }

    fn command(&self, id: &str) -> String {
        format!("CAPY_HOME={} capy -r {}", self.home.display(), short(id))
    }

    fn info(&self, id: &str) -> Option<Value> {
        let file = self.home.join("run").join(format!("{id}.json"));
        serde_json::from_slice(&fs::read(file).ok()?).ok()
    }

    fn pid(&self, id: &str) -> i64 {
        self.info(id).expect("a run file")["pid"].as_i64().unwrap()
    }

    /// The thread's line in `capy threads --json`
    fn listed(&self, id: &str) -> Value {
        let list: Value = serde_json::from_str(&self.run(&["threads", "--json"])).unwrap();
        let mut rows = list.as_array().unwrap().iter();
        rows.find(|row| row["id"] == id).expect("listed").clone()
    }

    fn journal(&self, id: &str) -> Vec<Value> {
        let file = self.home.join("threads").join(id).join("journal.jsonl");
        let text = fs::read_to_string(file).unwrap();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.home.join("logs/daemon.log")).unwrap_or_default()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("--- daemon.log\n{}", self.log());
        }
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
                kill(pid, Signal::KILL);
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

fn kill(pid: i64, signal: Signal) {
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

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn short(id: &str) -> String {
    id.chars().filter(|&c| c != '-').take(12).collect()
}

fn says(text: &str) -> Value {
    json!({"events": [{"text": text}]})
}

/// A process this test started; killed when dropped
struct Process(Child);

impl Process {
    fn ended(&mut self) -> Option<i32> {
        wait_for("the process to end", || self.0.try_wait().unwrap()).code()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ---------------------------------------------------------------------------------------------------------------
// A terminal

/// capy in a pseudo-terminal of its own, with this process as the terminal
struct Tui {
    process: Process,
    keyboard: File,
    screen: Arc<Mutex<Screen>>,
    /// Every byte so far
    output: Arc<Mutex<Vec<u8>>>,
    /// The end that programs have, so that the terminal stays when they are gone
    terminal: Option<File>,
    reader: Option<std::thread::JoinHandle<()>>,
}

/// Start the command in a new pseudo-terminal. Our end of it, and the command's
fn in_terminal(mut command: Command) -> (Process, File, File) {
    // Not openpt(): capy would inherit this end, and closing it here wouldn't close the terminal. macOS refuses with an
    // error of its own (-6) when two are opened at the same moment
    let ours = wait_for("a terminal", || {
        let mut options = File::options();
        options.read(true).write(true).open("/dev/ptmx").ok()
    });
    grantpt(&ours).unwrap();
    unlockpt(&ours).unwrap();
    let path = PathBuf::from(ptsname(&ours, Vec::new()).unwrap().into_string().unwrap());
    let theirs = File::options().read(true).write(true).open(path).unwrap();
    let size = Winsize {
        ws_row: ROWS,
        ws_col: COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(&theirs, size).unwrap();
    let end = || Stdio::from(OwnedFd::from(theirs.try_clone().unwrap()));
    command.stdin(end()).stdout(end()).stderr(end());
    // Its own session with this as its terminal, or crossterm would talk to the one `cargo test` runs in.
    // SAFETY: only system calls between fork and exec
    unsafe {
        command.pre_exec(|| {
            rustix::process::setsid()?;
            rustix::process::ioctl_tiocsctty(rustix::stdio::stdin())?;
            Ok(())
        });
    }
    let process = Process(command.spawn().unwrap());
    (process, ours, theirs)
}

impl Tui {
    fn start(command: Command) -> Self {
        let (process, mut output, terminal) = in_terminal(command);
        let keyboard = output.try_clone().unwrap();
        let mut answers = output.try_clone().unwrap();
        let screen = Arc::new(Mutex::new(Screen::default()));
        let shared = screen.clone();
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let all = bytes.clone();
        let reader = std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            // An error means that nobody has the other end any more, like 0
            while let Ok(read @ 1..) = output.read(&mut buffer) {
                all.lock().unwrap().extend_from_slice(&buffer[..read]);
                let asked = shared.lock().unwrap().feed(&buffer[..read]);
                if asked {
                    let _ = answers.write_all(b"\x1b[?1;2c");
                }
            }
        });
        Self {
            process,
            keyboard,
            screen,
            output: bytes,
            terminal: Some(terminal),
            reader: Some(reader),
        }
    }

    fn press(&mut self, keys: &str) {
        self.keyboard.write_all(keys.as_bytes()).unwrap();
    }

    fn send(&mut self, message: &str) {
        self.press(message);
        self.shows(message);
        self.press("\r");
    }

    fn text(&self) -> String {
        self.screen.lock().unwrap().text()
    }

    /// Wait until the screen shows this, however the lines are broken
    fn shows(&mut self, what: &str) {
        self.until(what, |text| text.contains(what));
    }

    fn until(&mut self, what: &str, done: impl Fn(&str) -> bool) {
        let start = Instant::now();
        loop {
            let text = self.text();
            if done(&flat(&text)) {
                return;
            }
            let ended = self.process.0.try_wait().unwrap();
            if start.elapsed() > SOON || ended.is_some() {
                if let Ok(script) = std::env::var("CAPY_STUCK") {
                    let id = self.process.0.id().to_string();
                    let said = Command::new("bash")
                        .args(["-c", &script, "stuck", &id])
                        .output();
                    println!("STUCK {}", stdout(&said.unwrap()));
                }
                // What came last may be waiting for its end
                let output = self.output.lock().unwrap();
                let last = output[output.len().saturating_sub(300)..].escape_ascii();
                panic!("no {what:?} ({ended:?}):\n{text}\nThe last output: {last}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Press Ctrl+C; what is on the terminal afterwards
    fn quit(mut self) -> String {
        self.press("\x03");
        let (code, text) = self.ended();
        assert_eq!(code, Some(0), "{text}");
        text
    }

    /// Wait for the end. The exit code, and what is on the terminal afterwards
    fn ended(&mut self) -> (Option<i32>, String) {
        let code = self.process.ended();
        self.terminal = None;
        // Ends only when nobody has the terminal any more, a daemon neither
        self.reader.take().unwrap().join().unwrap();
        (code, self.text().trim().to_string())
    }
}

fn flat(text: &str) -> String {
    let words = text.split(|c: char| c.is_whitespace() || c == '│' || c == '█');
    words
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// As much of a terminal as ratatui uses: moving the cursor, clearing, and characters one column wide
struct Screen {
    cells: Vec<Vec<char>>,
    row: usize,
    column: usize,
    /// The end of the output so far that isn't complete yet
    rest: Vec<u8>,
}

impl Default for Screen {
    fn default() -> Self {
        Self {
            cells: vec![vec![' '; COLUMNS.into()]; ROWS.into()],
            row: 0,
            column: 0,
            rest: Vec::new(),
        }
    }
}

impl Screen {
    fn text(&self) -> String {
        let rows = self.cells.iter().map(|row| row.iter().collect::<String>());
        rows.map(|row| row.trim_end().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Take output in. True if the program asks what terminal this is
    fn feed(&mut self, bytes: &[u8]) -> bool {
        self.rest.extend_from_slice(bytes);
        let bytes = std::mem::take(&mut self.rest);
        let mut asked = false;
        let mut at = 0;
        while at < bytes.len() {
            match self.one(&bytes[at..], &mut asked) {
                Some(taken) => at += taken,
                None => break,
            }
        }
        self.rest = bytes[at..].to_vec();
        asked
    }

    /// One character or escape sequence; its length, None if it isn't complete
    fn one(&mut self, bytes: &[u8], asked: &mut bool) -> Option<usize> {
        match bytes[0] {
            0x1b => match *bytes.get(1)? {
                b'[' => {
                    let end = 2 + bytes[2..].iter().position(|b| (0x40..=0x7e).contains(b))?;
                    let parameters = std::str::from_utf8(&bytes[2..end]).unwrap();
                    *asked |= bytes[end] == b'c';
                    self.control(parameters, bytes[end]);
                    Some(end + 1)
                }
                b']' => {
                    let end = bytes.iter().position(|&b| b == 0x07);
                    let other = bytes.windows(2).position(|pair| pair == b"\x1b\\");
                    [end.map(|end| end + 1), other.map(|end| end + 2)]
                        .into_iter()
                        .flatten()
                        .min()
                }
                _ => Some(2),
            },
            b'\r' => {
                self.column = 0;
                Some(1)
            }
            b'\n' => {
                self.row = (self.row + 1).min(self.cells.len() - 1);
                Some(1)
            }
            0..0x20 => Some(1),
            first => {
                let length = match first {
                    0xf0.. => 4,
                    0xe0.. => 3,
                    0xc0.. => 2,
                    _ => 1,
                };
                let c = std::str::from_utf8(bytes.get(..length)?).unwrap();
                if let Some(cell) = self.cells[self.row].get_mut(self.column) {
                    *cell = c.chars().next().unwrap();
                }
                self.column += 1;
                Some(length)
            }
        }
    }

    fn control(&mut self, parameters: &str, what: u8) {
        let number = |n: usize| -> usize {
            let number = parameters.split(';').nth(n).and_then(|n| n.parse().ok());
            number.unwrap_or(0)
        };
        match what {
            b'H' => {
                self.row = number(0).clamp(1, self.cells.len()) - 1;
                self.column = number(1).max(1) - 1;
            }
            b'J' => self.cells = Screen::default().cells,
            b'K' => {
                let from = self.column.min(COLUMNS.into());
                self.cells[self.row][from..].fill(' ');
            }
            // To the alternate screen or back
            b'h' | b'l' if parameters == "?1049" => *self = Self::default(),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The TUI

#[test]
fn the_tui_is_a_client_of_a_background_process() {
    let sandbox = Sandbox::new(&[
        json!({"events": [
            {"text": "Let me look."},
            {"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": "echo from-the-tool"}}},
        ]}),
        says("All good here."),
    ]);
    let mut tui = sandbox.tui(&[]);
    tui.send("how is it?");
    tui.shows("All good here.");
    tui.shows("echo from-the-tool");
    let id = sandbox.thread();
    sandbox.logged("turn 1 ended", 1);
    assert_ne!(sandbox.pid(&id), i64::from(tui.process.0.id()));
    // The run file follows a moment after the turn
    wait_for("the state in the list", || {
        let row = sandbox.listed(&id);
        let list = sandbox.run(&["threads"]);
        let said = list.lines().next()?.ends_with("  idle");
        (row["live"] == true && row["state"] == "idle" && said).then_some(())
    });
    // Whether it knows that the turn is over is a matter of timing. Another one is told when it attaches
    assert!(tui.quit().ends_with(&sandbox.command(&id)));
    let mut tui = sandbox.tui(&["-c"]);
    tui.shows("All good here.");
    assert_eq!(tui.quit(), sandbox.to_continue(&id));
}

#[test]
fn quitting_in_the_middle_of_a_turn_detaches() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[
        json!({"events": [{"text": "Half of it"}, {"wait_for_file": sandbox.path("go")}, {"text": " and the rest."}]}),
    ]);
    let mut tui = sandbox.tui(&[]);
    tui.send("take your time");
    tui.shows("Half of it");
    let id = sandbox.thread();
    let name = &*short(&id);
    assert_eq!(tui.quit(), sandbox.to_go_back(&id));
    // The run file follows a moment after the turn
    wait_for("the state in the list", || {
        let list = sandbox.run(&["threads"]);
        list.lines().next()?.ends_with("  running").then_some(())
    });

    // Back in the middle, and again after the end
    let mut tui = sandbox.tui(&["-c"]);
    tui.shows("Half of it");
    assert!(tui.text().contains("take your time"));
    sandbox.open("go");
    tui.shows("Half of it and the rest.");
    assert!(tui.quit().ends_with(&sandbox.command(&id)));
    let mut tui = sandbox.tui(&["-r", name]);
    tui.shows("Half of it and the rest.");
    assert_eq!(tui.quit(), sandbox.to_continue(&id));
}

#[test]
fn quitting_names_the_thread_that_is_open() {
    let sandbox = Sandbox::new(&[says("One.")]);
    // Nothing was said, so there is nothing to continue
    assert_eq!(sandbox.tui(&[]).quit(), "");
    let mut tui = sandbox.tui(&[]);
    tui.send("first");
    tui.shows("One.");
    let first = sandbox.thread();
    sandbox.logged("turn 1 ended", 1);
    tui.shows("Ask anything, or type / for commands");
    tui.press("/new\r");
    tui.shows("New thread");
    // The one from before is not the one that is open
    assert_eq!(tui.quit(), "");

    let mut tui = sandbox.tui(&[]);
    tui.send("second");
    tui.shows("One.");
    sandbox.logged("turn 1 ended", 2);
    tui.shows("Ask anything, or type / for commands");
    tui.press(&format!("/resume {first}\r"));
    tui.shows("Resumed thread");
    assert_eq!(tui.quit(), sandbox.to_continue(&first));
}

#[test]
fn quitting_a_thread_that_is_not_saved_says_nothing() {
    let sandbox = Sandbox::new(&[says("One.")]);
    fs::create_dir(&sandbox.home).unwrap();
    let config = "[threads]\npersist = false\n";
    fs::write(sandbox.home.join("config.toml"), config).unwrap();
    for no_daemon in ["", "1"] {
        let mut command = sandbox.capy(&[]);
        command.env("CAPY_NO_DAEMON", no_daemon);
        let mut tui = Tui::start(command);
        tui.shows("switch model");
        tui.send("first");
        tui.shows("One.");
        assert_eq!(tui.quit(), "");
    }
}

/// With the threads in ~/.capy the id is enough. No colours with NO_COLOR
#[test]
fn the_printed_command_works_as_it_is() {
    let sandbox = Sandbox::new(&[says("One.")]);
    let capy = |args: &[&str], no_color: &str| {
        let mut command = sandbox.capy(args);
        command
            .env_remove("CAPY_HOME")
            .env("HOME", sandbox.dir.path().canonicalize().unwrap())
            .env("NO_COLOR", no_color)
            .env("CAPY_NO_DAEMON", "1");
        let mut tui = Tui::start(command);
        tui.shows("switch model");
        tui
    };
    let mut tui = capy(&[], "");
    tui.send("first");
    tui.shows("One.");
    let said = tui.quit();
    let (label, command) = said.split_once("  ").unwrap();
    assert_eq!(label, "To continue this thread:");
    let words: Vec<&str> = command.split(' ').collect();
    assert_eq!(words[0], "capy");
    let mut tui = capy(&words[1..], "1");
    tui.shows("One.");
    let output = tui.output.clone();
    assert_eq!(tui.quit(), said);
    let output = output.lock().unwrap();
    let plain = format!("\r\n{label}  {command}\r\n\r\n");
    assert!(
        output.ends_with(plain.as_bytes()),
        "{}",
        String::from_utf8_lossy(&output)
    );
}

#[test]
fn a_killed_daemon_is_replaced_and_the_screen_stays() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[
        json!({"events": [{"text": "Half of it"}, {"wait_for_file": sandbox.path("never")}]}),
    ]);
    let mut tui = sandbox.tui(&[]);
    tui.send("take your time");
    tui.shows("Half of it");
    let id = sandbox.thread();
    let first = sandbox.pid(&id);
    // The next process starts from the top of the script
    sandbox.script(&[
        json!({"expect": {"last_user_text": "continue"}, "events": [{"text": "Picked up."}]}),
    ]);
    kill(first, Signal::KILL);
    tui.shows("background process for this thread stopped unexpectedly and was started again");
    tui.shows("interrupted: capy stopped before this turn finished");
    tui.shows("to pick it up");
    let text = flat(&tui.text());
    assert_eq!(text.matches("take your time").count(), 1, "{text}");
    assert_eq!(text.matches("Half of it").count(), 1, "{text}");
    assert_ne!(sandbox.pid(&id), first);
    let journal = sandbox.journal(&id);
    let end = journal.last().unwrap();
    assert!(end.to_string().contains("interrupted"), "{end}");
    let seqs: Vec<u64> = journal
        .iter()
        .map(|record| record["seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, (0..journal.len() as u64).collect::<Vec<_>>());
    tui.send("continue");
    tui.shows("Picked up.");
    assert!(tui.quit().ends_with(&sandbox.command(&id)));
}

#[test]
fn a_compacted_thread_goes_on_from_its_summary() {
    let sandbox = Sandbox::new(&[]);
    let long = "a long answer ".repeat(2_000);
    let go = sandbox.path("go");
    let summary = "## Goal\nCount the stars\n\n## Next step\nLook up";
    sandbox.script(&[
        says(&long),
        json!({"expect": {"last_user_contains": "special care of this: the stars"},
            "events": [{"wait_for_file": go}, {"text": summary}]}),
        json!({"expect": {"messages": 2, "last_user_text": "how many?"}, "events": [{"text": "Seven."}]}),
    ]);
    let mut tui = sandbox.tui(&[]);
    tui.send("count them");
    tui.shows("a long answer");
    let id = sandbox.thread();
    sandbox.logged("turn 1 ended", 1);
    tui.shows("Ask anything, or type / for commands");
    tui.send("/compact the stars");
    tui.shows("✻ compacting");
    // Written meanwhile: it waits
    tui.send("how many?");
    tui.shows("steer how many?");
    std::fs::write(&go, "").unwrap();
    tui.shows("Seven.");
    tui.shows("▸ Compacted ·");
    assert!(tui.quit().ends_with(&sandbox.command(&id)));

    // Another process has only the file
    sandbox.run(&["threads", "stop", &short(&id)]);
    sandbox.script(&[
        json!({"expect": {"messages": 4, "last_user_text": "sure?"}, "events": [{"text": "Quite sure."}]}),
    ]);
    // The welcome is above the screen
    let mut tui = Tui::start(sandbox.capy(&["-c"]));
    tui.shows("▸ Compacted ·");
    tui.send("sure?");
    tui.shows("Quite sure.");
}

#[test]
fn a_thread_can_be_stopped_from_elsewhere_and_started_again() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[
        json!({"events": [{"text": "Half of it"}, {"wait_for_file": sandbox.path("never")}]}),
    ]);
    let mut tui = sandbox.tui(&[]);
    tui.send("take your time");
    tui.shows("Half of it");
    let id = sandbox.thread();
    let name = &*short(&id);
    sandbox.script(&[says("Here I am.")]);
    assert_eq!(
        sandbox.run(&["threads", "stop", name]),
        format!("Stopped thread {name}\n")
    );
    assert_eq!(sandbox.info(&id), None);
    let row = sandbox.listed(&id);
    assert_eq!((&row["live"], &row["state"]), (&json!(false), &Value::Null));
    tui.shows("The process running this thread has ended. Send a message to start it again");
    // Stopped means stopped: the client doesn't start it again by itself
    assert_eq!(
        sandbox.run(&["threads", "stop", name]),
        format!("Thread {name} isn't running\n")
    );
    tui.send("still there?");
    tui.shows("Here I am.");
    assert!(sandbox.info(&id).is_some());
    let text = flat(&tui.text());
    assert_eq!(text.matches("still there?").count(), 1, "{text}");
    assert!(!text.contains("unexpectedly"), "{text}");
    drop(tui);

    let output = sandbox.capy(&["threads", "stop", "ffffffff"]).output();
    let output = output.unwrap();
    assert!(!output.status.success() && !stderr(&output).is_empty());
}

#[test]
fn a_process_that_hangs_can_be_stopped_by_force() {
    let sandbox = Sandbox::new(&[says("Hi.")]);
    let mut tui = sandbox.tui(&[]);
    tui.send("hello");
    tui.shows("Hi.");
    let id = sandbox.thread();
    let name = &*short(&id);
    assert!(tui.quit().ends_with(&sandbox.command(&id)));
    let pid = sandbox.pid(&id);
    kill(pid, Signal::STOP);
    let stopped = sandbox.run(&["threads", "stop", name, "--force"]);
    assert_eq!(stopped, format!("Stopped thread {name} (pid {pid})\n"));
    assert_eq!(sandbox.info(&id), None);
    let mut tui = sandbox.tui(&["-c"]);
    tui.shows("Hi.");
}

#[test]
fn attach_works_from_any_directory() {
    let sandbox = Sandbox::new(&[says("Hi.")]);
    let mut tui = sandbox.tui(&[]);
    tui.send("hello");
    tui.shows("Hi.");
    let id = sandbox.thread();
    assert!(tui.quit().ends_with(&sandbox.command(&id)));
    let elsewhere = sandbox.path("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let mut command = sandbox.capy(&["attach", &id[..13]]);
    command.current_dir(&elsewhere);
    let mut tui = Tui::start(command);
    tui.shows("Hi.");
    // The thread's directory, not this one
    tui.shows(&sandbox.work.display().to_string());
    assert_eq!(tui.quit(), sandbox.to_continue(&id));

    let (code, said) = Tui::start(sandbox.capy(&["attach", "ffffffff"])).ended();
    assert_eq!(code, Some(1));
    assert!(said.contains("ffffffff"), "{said}");
    // Not even the id is optional
    let output = sandbox.capy(&["attach"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
}

/// Another version of capy than the one under test. scripts/test-upgrade.sh gives a real one; without it, a script
/// that claims to be one when it is asked, and otherwise runs the same binary
const NEXT: &str = "0.99.0";

impl Sandbox {
    /// Write an executable that is the next version. `adopt`: what it does instead of taking over a daemon's thread
    fn next(&self, path: &Path, adopt: &str) {
        let second = std::env::var_os("CAPY_TEST_NEXT").map(PathBuf::from);
        if let Some(second) = &second
            && adopt.is_empty()
        {
            fs::copy(second, path).unwrap();
            return;
        }
        let real = second.unwrap_or_else(|| env!("CARGO_BIN_EXE_capy").into());
        let real = real.display();
        let script = format!(
            r#"#!/bin/sh
real='{real}'
case "$*" in
  --version) echo 'capy {NEXT}'; exit ;;
  'daemon --preflight') "$real" "$@" | sed 's/"version":"[^"]*"/"version":"{NEXT}"/'; exit ;;
  *--adopt*) {adopt}
     ;;
esac
exec "$real" "$@"
"#
        );
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A window of the next version comes to the thread. The connection it said hello on
    fn newer_client(&self, id: &str, exe: &Path) -> UnixStream {
        let socket = self.info(id).unwrap()["socket"].clone();
        let mut stream = UnixStream::connect(socket.as_str().unwrap()).unwrap();
        let hello = json!({"capy": "hello", "protocol": {"min": 1, "max": 1},
            "client": {"kind": "tui", "version": NEXT, "exe": exe}, "capabilities": [],
            "token": fs::read_to_string(self.home.join("run/token")).ok()});
        writeln!(stream, "{hello}").unwrap();
        stream
    }

    fn logged(&self, what: &str, times: usize) {
        wait_for(what, || {
            (self.log().matches(what).count() >= times).then_some(())
        });
    }
}

#[test]
fn a_tui_stays_while_its_daemon_is_upgraded() {
    let sandbox = Sandbox::new(&[says("One.")]);
    let mut tui = sandbox.tui(&[]);
    tui.send("first");
    tui.shows("One.");
    let id = sandbox.thread();
    let pid = sandbox.pid(&id);
    // The next process starts from the top of the script, with the conversation so far
    sandbox.script(&[
        json!({"expect": {"messages": 3, "last_user_text": "second"}, "events": [{"text": "Two."}]}),
    ]);
    let next = sandbox.path("next");
    sandbox.next(&next, "");
    let _window = sandbox.newer_client(&id, &next);
    tui.shows("Background process updated to");
    sandbox.logged("now capy ", 1);
    tui.send("second");
    tui.shows("Two.");
    assert_eq!(sandbox.pid(&id), pid);
    let text = flat(&tui.text());
    for once in ["first", "One.", "second", "Two."] {
        assert_eq!(text.matches(once).count(), 1, "{once}: {text}");
    }
    // But for what a system without a sandbox says
    let warned = text.replace("⚠ No sandbox", "");
    assert!(!warned.contains("⚠"), "{text}");
    assert!(tui.quit().ends_with(&sandbox.command(&id)));
}

#[test]
fn a_version_that_dies_taking_over_is_given_up_on() {
    let sandbox = Sandbox::new(&[says("One.")]);
    let mut tui = sandbox.tui(&[]);
    tui.send("first");
    tui.shows("One.");
    let id = sandbox.thread();
    sandbox.script(&[says("Two.")]);
    let next = sandbox.path("next");
    sandbox.next(&next, "kill -9 $$");
    for times in 1..=2 {
        let daemon = sandbox.pid(&id);
        let _window = sandbox.newer_client(&id, &next);
        sandbox.logged("died while it took over this thread", times);
        wait_for("another daemon", || {
            (sandbox.info(&id)?["pid"].as_i64()? != daemon).then_some(())
        });
        // The TUI is back before the next window comes
        sandbox.logged("tui client, capy 0.1.0: attached", 1 + times);
    }
    let state = fs::read(sandbox.home.join("update.json")).unwrap();
    let state: Value = serde_json::from_slice(&state).unwrap();
    assert_eq!(
        (&state["bad"], &state["suspect"]),
        (&json!([NEXT]), &json!([]))
    );
    // Nobody follows that version again
    let switches = sandbox.log().matches("switching from").count();
    let _window = sandbox.newer_client(&id, &next);
    tui.shows("stopped unexpectedly and was started again");
    tui.send("second");
    tui.shows("Two.");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(sandbox.log().matches("switching from").count(), switches);
}

#[test]
fn an_update_restarts_the_tui_and_the_turn_goes_on() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[
        json!({"events": [{"text": "Half of it"}, {"wait_for_file": sandbox.path("go")}, {"text": " and the rest."}]}),
    ]);
    // Both versions as install.sh lays them out
    let install = |version: &str, write: &dyn Fn(&Path)| {
        let dir = sandbox.home.join("versions").join(version);
        fs::create_dir_all(&dir).unwrap();
        write(&dir.join("capy"));
        let current = sandbox.home.join("current");
        let _ = fs::remove_file(&current);
        std::os::unix::fs::symlink(format!("versions/{version}"), current).unwrap();
    };
    install(env!("CARGO_PKG_VERSION"), &|path| {
        fs::copy(env!("CARGO_BIN_EXE_capy"), path).unwrap();
    });
    let like = sandbox.capy(&[]);
    let mut command = Command::new(sandbox.home.join("current/capy"));
    command.env_clear().current_dir(&sandbox.work);
    for (name, value) in like.get_envs() {
        command.env(name, value.unwrap());
    }
    // No look for real updates
    command.env("CI", "1");
    let mut tui = Tui::start(command);
    tui.shows("switch model");
    tui.send("take your time");
    tui.shows("Half of it");
    let id = sandbox.thread();
    let daemon = sandbox.pid(&id);
    install(NEXT, &|path| sandbox.next(path, ""));
    // On a line above the draft
    tui.press("keep this");
    tui.shows("keep this");
    tui.press("\x1b[H/update\x1b\r");
    tui.shows("/update");
    tui.press("\r");
    let client = i64::from(tui.process.0.id());
    tui.until("new client", |text| {
        // It says so for a moment only
        assert!(!text.contains("Couldn't restart"), "{text}");
        command_line(client).contains("attach")
    });
    assert!(command_line(client).contains(&id));
    tui.shows("Half of it");
    tui.shows("keep this");
    sandbox.open("go");
    tui.shows("Half of it and the rest.");
    assert_eq!(sandbox.pid(&id), daemon);
    assert!(tui.quit().ends_with(&sandbox.command(&id)));
}

#[test]
fn without_a_background_process_the_thread_runs_in_the_tui() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[
        json!({"events": [{"text": "Half of it"}, {"wait_for_file": sandbox.path("never")}]}),
    ]);
    let no_trace = |id: &str| {
        assert_eq!(sandbox.info(id), None);
        assert!(!sandbox.home.join("logs").exists());
    };
    let mut command = sandbox.capy(&[]);
    command.env("CAPY_NO_DAEMON", "1");
    let mut tui = Tui::start(command);
    tui.shows("switch model");
    tui.send("take your time");
    tui.shows("Half of it");
    let id = sandbox.thread();
    no_trace(&id);
    let list = sandbox.run(&["threads"]);
    assert!(list.lines().next().unwrap().ends_with("  in use"), "{list}");
    // Quitting ends it all
    assert_eq!(tui.quit(), sandbox.to_continue(&id));
    let journal = sandbox.journal(&id);
    assert!(journal.last().unwrap().to_string().contains("cancelled"));

    // The same by the config
    fs::write(
        sandbox.home.join("config.toml"),
        "[daemon]\nenabled = false\n",
    )
    .unwrap();
    let mut tui = sandbox.tui(&["-c"]);
    tui.shows("take your time");
    assert_eq!(tui.quit(), sandbox.to_continue(&id));
    no_trace(&id);
}

#[test]
fn when_no_background_process_can_start_the_tui_hosts_the_thread() {
    let sandbox = Sandbox::new(&[says("Hi.")]);
    // A capy home too deep for a socket path, and a runtime directory that others may write to
    let deep = sandbox.home.join("d".repeat(120));
    let runtime = sandbox.path("runtime");
    fs::create_dir_all(&deep).unwrap();
    fs::create_dir_all(runtime.join("capy")).unwrap();
    fs::set_permissions(runtime.join("capy"), fs::Permissions::from_mode(0o777)).unwrap();
    let mut command = sandbox.capy(&[]);
    command
        .env("CAPY_HOME", &deep)
        .env("XDG_RUNTIME_DIR", &runtime);
    let mut tui = Tui::start(command);
    tui.shows("Running without a background process");
    tui.send("hello");
    tui.shows("Hi.");
    assert!(tui.quit().starts_with("To continue this thread:"));
}

// ---------------------------------------------------------------------------------------------------------------
// capy -p

#[test]
fn a_tui_can_watch_a_print_run() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[
        json!({"events": [{"text": "Half of it"}, {"wait_for_file": sandbox.path("go")}, {"text": " and the rest."}]}),
    ]);
    let run = sandbox.capy(&["-p", "count the files"]).spawn().unwrap();
    let mut run = Process(run);
    let id = sandbox.thread();
    wait_for("its socket", || sandbox.info(&id));
    assert_eq!(sandbox.pid(&id), i64::from(run.0.id()));
    let mut tui = sandbox.tui(&["attach", &id]);
    tui.shows("count the files");
    tui.shows("Half of it");
    wait_for("the state in the list", || {
        (sandbox.listed(&id)["state"] == "running").then_some(())
    });
    sandbox.open("go");
    tui.shows("Half of it and the rest.");
    assert_eq!(run.ended(), Some(0));
    let mut out = String::new();
    let mut stdout = run.0.stdout.take().unwrap();
    stdout.read_to_string(&mut out).unwrap();
    assert_eq!(out.trim(), "Half of it and the rest.");
    // The run is over, and its process with it. The thread goes on when it is wanted
    tui.shows("The process running this thread has ended");
    sandbox.script(&[says("Twelve.")]);
    tui.send("how many?");
    tui.shows("Twelve.");
    assert_ne!(sandbox.pid(&id), i64::from(run.0.id()));
}

#[test]
fn a_watched_print_run_still_stops_on_ctrl_c() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[
        json!({"events": [{"text": "Half of it"}, {"wait_for_file": sandbox.path("never")}]}),
    ]);
    let run = sandbox.capy(&["-p", "count the files"]).spawn().unwrap();
    let mut run = Process(run);
    let id = sandbox.thread();
    wait_for("its socket", || sandbox.info(&id));
    let mut tui = sandbox.tui(&["attach", &id]);
    tui.shows("Half of it");
    kill(run.0.id().into(), Signal::INT);
    assert_eq!(run.ended(), Some(130));
    tui.shows("The process running this thread has ended");
    assert_eq!(sandbox.info(&id), None);
}

#[test]
fn a_detached_run_goes_on_by_itself() {
    let sandbox = Sandbox::new(&[]);
    let gated = |gate: &str, text: &str| json!({"events": [{"wait_for_file": sandbox.path(gate)}, {"text": text}]});
    sandbox.script(&[gated("one", "One done.")]);
    let id = sandbox.run(&["-p", "--detach", "do one"]);
    let id = id.trim();
    assert_eq!(id, sandbox.thread());
    wait_for("the state in the list", || {
        (sandbox.listed(id)["state"] == "running").then_some(())
    });
    let mut tui = sandbox.tui(&["attach", id]);
    tui.shows("do one");
    sandbox.open("one");
    tui.shows("One done.");
    drop(tui);

    // More of the same thread, by the id and as JSON
    wait_for("the process to end", || {
        sandbox.info(id).is_none().then_some(())
    });
    sandbox.script(&[gated("two", "Two done.")]);
    let args = ["-p", "--detach", "--output-format", "json"];
    let args = [&args[..], &["--resume", id, "do two"]].concat();
    let reply: Value = serde_json::from_str(&sandbox.run(&args)).unwrap();
    assert_eq!(reply, json!({"type": "detached", "thread": id}));
    // Busy: nothing is queued behind it
    let output = sandbox.capy(&["-p", "--detach", "-c", "do three"]).output();
    let output = output.unwrap();
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("Wait until this reply finishes"),
        "{}{}",
        stdout(&output),
        stderr(&output)
    );
    sandbox.open("two");
    // It leaves by itself when it is done, however long daemons linger
    wait_for("the process to end", || {
        sandbox.info(id).is_none().then_some(())
    });
    let journal = sandbox.journal(id);
    assert!(journal.iter().any(|r| r.to_string().contains("Two done.")));

    let mut command = sandbox.capy(&["-p", "--detach", "do four"]);
    let output = command.env("CAPY_NO_DAEMON", "1").output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
}

#[test]
fn a_print_run_continues_a_thread_that_a_tui_has_open() {
    let sandbox = Sandbox::new(&[says("One."), says("Two.")]);
    let mut tui = sandbox.tui(&[]);
    tui.send("first");
    tui.shows("One.");
    let id = sandbox.thread();
    sandbox.logged("turn 1 ended", 1);
    let pid = sandbox.pid(&id);
    assert_eq!(sandbox.run(&["-p", "-c", "second"]).trim(), "Two.");
    tui.shows("second");
    tui.shows("Two.");
    assert_eq!(sandbox.pid(&id), pid);
}
