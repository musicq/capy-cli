//! However the TUI ends, the terminal is as it was before (docs/design/production.md, section 3).
//!
//! capy runs under a shell here, as it does for users: the shell keeps the terminal when capy is gone, and says how it
//! ended.

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::termios::{LocalModes, tcgetattr};

use super::processes::{exists, is_asleep, is_running, long_sleep};
use super::*;

/// Runs a command as an interactive shell does: in a process group of its own that has the terminal. Each line that the
/// test types afterwards brings it back from being suspended. No loop: bash leaves one when a command is suspended
const SHELL: &str = r#"set -m
sh -c 'echo $$ > "$PID_FILE"; exec "$@"' sh "$@"
echo "[ended with $?]"
read line; fg > /dev/null; echo "[ended with $?]"
read line; fg > /dev/null; echo "[ended with $?]"
read line"#;

/// Turned on while the TUI runs: the alternate screen, the mouse, focus, paste
const MODES: [&str; 6] = ["?1049", "?1000", "?1003", "?1006", "?1004", "?2004"];

/// A TUI under a shell
struct Shell {
    tui: Tui,
    /// The terminal's settings before capy changed them
    before: String,
    pid_file: PathBuf,
}

impl Shell {
    fn start(capy: &Command) -> Self {
        // A program that changes nothing shows what a new terminal has
        let mut other = Command::new("cat");
        other.env_clear();
        let before = settings(&Tui::start(other));
        let pid_file = capy.get_current_dir().unwrap().join("capy.pid");
        let _ = fs::remove_file(&pid_file);
        let mut shell = in_script(SHELL, capy);
        shell.env("PID_FILE", &pid_file);
        Self {
            tui: Tui::start(shell),
            before,
            pid_file,
        }
    }

    /// Once it has drawn its first screen
    fn open(capy: &Command) -> Self {
        let mut shell = Self::start(capy);
        shell.tui.shows("switch model");
        shell.assert_taken();
        shell
    }

    fn kill(&self, signal: Signal) {
        kill(number(&self.pid_file), signal);
    }

    fn output(&self) -> String {
        String::from_utf8_lossy(&self.tui.output.lock().unwrap()).into_owned()
    }

    fn assert_taken(&self) {
        assert_ne!(settings(&self.tui), self.before);
        assert_eq!(modes(&self.output()), MODES);
    }

    /// Wait until the shell says that capy ended like this, and look at the terminal. What is on it
    fn ends_with(&mut self, code: i32) -> String {
        self.tui.shows(&format!("[ended with {code}]"));
        assert_eq!(settings(&self.tui), self.before);
        let output = self.output();
        assert_eq!(modes(&output), [""; 0]);
        // The cursor may have been hidden, and the pointer a hand
        assert!(output.contains("\x1b[?25h") && output.contains("\x1b]22;\x1b\\"));
        // The title is on a stack
        let titles = ["\x1b[22;2t", "\x1b[23;2t"].map(|how| output.matches(how).count());
        assert!(titles[0] > 0 && titles[0] == titles[1], "{titles:?}");
        self.tui.text()
    }
}

/// A shell script that gets the command as its arguments, and the same environment and directory
fn in_script(script: &str, capy: &Command) -> Command {
    let mut shell = Command::new("sh");
    // Interactive, or bash doesn't notice that a command was suspended
    shell.args(["-i", "-c", script, "sh"]);
    shell.arg(capy.get_program()).args(capy.get_args());
    shell
        .env_clear()
        .current_dir(capy.get_current_dir().unwrap());
    for (name, value) in capy.get_envs() {
        shell.env(name, value.unwrap());
    }
    shell
}

/// The modes that are on after this output
fn modes(output: &str) -> Vec<&'static str> {
    let is_on = |mode: &&str| {
        let count = |end| output.matches(&format!("\x1b[{mode}{end}")).count();
        let [on, off] = ['h', 'l'].map(count);
        assert!(on == off || on == off + 1, "{mode}: {on} and {off}");
        on > off
    };
    MODES.into_iter().filter(is_on).collect()
}

/// What a script wrote into the file
fn number(file: &Path) -> i64 {
    wait_for("the number", || {
        fs::read_to_string(file).ok()?.trim().parse().ok()
    })
}

/// The settings that `stty` shows
fn settings(tui: &Tui) -> String {
    let settings = tcgetattr(tui.terminal.as_ref().unwrap()).unwrap();
    // macOS sets this one by itself when lines are read again
    let local = settings.local_modes - LocalModes::PENDIN;
    format!(
        "{:?} {:?} {:?} {local:?} {:?}",
        settings.input_modes, settings.output_modes, settings.control_modes, settings.special_codes
    )
}

#[test]
fn quitting_gives_the_terminal_back() {
    let sandbox = Sandbox::new(&[]);
    let mut shell = Shell::open(&sandbox.capy(&[]));
    shell.tui.press("\x03");
    shell.ends_with(0);
}

#[test]
fn without_a_terminal_nothing_is_started() {
    let sandbox = Sandbox::new(&[]);
    for args in [&[][..], &["-c"], &["attach", "ffffffff"]] {
        let (_, said) = Tui::start(in_script(WITHOUT, &sandbox.capy(args))).ended();
        // On a busy machine the shell itself sometimes complains about its own job control
        let of_capy = |line: &&str| !line.starts_with("sh: child setpgid");
        let said: Vec<&str> = said.lines().filter(of_capy).collect();
        let lines = [
            "capy: the TUI needs a terminal. For scripts there is capy -p",
            "[2]",
        ];
        assert_eq!(said, [lines; 3].concat());
    }
    assert!(!sandbox.home.exists());
}

/// stdin, stdout and both are something else
const WITHOUT: &str = r#""$@" < /dev/null; echo "[$?]"
"$@" > /dev/null; echo "[$?]"
"$@" < /dev/null > /dev/null; echo "[$?]""#;

/// Read from our end of a terminal until this comes, answering nothing
fn read_until(terminal: &mut File, output: &mut String, what: &str) {
    rustix::io::ioctl_fionbio(&*terminal, true).unwrap();
    let mut buffer = [0; 4096];
    wait_for(what, || {
        if let Ok(read) = terminal.read(&mut buffer) {
            output.push_str(&String::from_utf8_lossy(&buffer[..read]));
        }
        output.contains(what).then_some(())
    });
}

impl Sandbox {
    /// The TUI hosts the thread itself, and the model starts a command that runs until it is killed
    fn hosting(&self, background: bool, command: &str) -> Command {
        let arguments = json!({"command": command, "background": background});
        self.script(&[
            json!({"events": [{"tool_call": {"id": "c1", "name": "bash", "arguments": arguments}}]}),
            says("It runs."),
        ]);
        let mut capy = self.capy(&[]);
        capy.env("CAPY_NO_DAEMON", "1");
        capy
    }

    fn assert_interrupted(&self) {
        let journal = self.journal(&self.thread());
        let end = journal.iter().find(|record| record["type"] == "turn_ended");
        assert_eq!(end.unwrap()["outcome"], "interrupted");
    }
}

fn command_runs(sleep: &str) {
    wait_for("the command", || is_asleep(sleep).then_some(()));
}

fn command_goes(marker: &str) {
    wait_for("the command to go", || (!is_running(marker)).then_some(()));
}

#[test]
fn a_signal_leaves_the_thread_running() {
    for signal in [Signal::TERM, Signal::HUP, Signal::INT] {
        let sandbox = Sandbox::new(&[]);
        sandbox.script(&[
            json!({"events": [{"text": "Half of it"}, {"wait_for_file": sandbox.path("go")}, {"text": " and the rest."}]}),
        ]);
        let mut shell = Shell::open(&sandbox.capy(&[]));
        shell.tui.send("take your time");
        shell.tui.shows("Half of it");
        let id = sandbox.thread();
        shell.kill(signal);
        let text = shell.ends_with(128 + signal.as_raw());
        assert!(text.contains(&sandbox.to_go_back(&id)), "{text}");
        sandbox.open("go");
        let mut tui = sandbox.tui(&["-c"]);
        tui.shows("Half of it and the rest.");
    }
}

#[test]
fn a_signal_interrupts_a_turn_that_only_the_tui_has() {
    let sandbox = Sandbox::new(&[]);
    let sleep = long_sleep();
    let mut shell = Shell::open(&sandbox.hosting(false, &sleep));
    shell.tui.send("start it");
    command_runs(&sleep);
    shell.kill(Signal::TERM);
    let text = shell.ends_with(143);
    assert!(
        text.contains(&sandbox.to_continue(&sandbox.thread())),
        "{text}"
    );
    sandbox.assert_interrupted();
    command_goes(&sleep);
}

/// The question before quitting is not for whoever sent the signal. And the second signal doesn't wait for a command
/// that takes its time
#[test]
fn a_signal_asks_nothing_and_a_second_one_ends_it_at_once() {
    let sandbox = Sandbox::new(&[]);
    // Never comes to the last one, which is its name
    let name = long_sleep();
    let stubborn =
        format!("trap 'touch asked' TERM; touch ready; while true; do sleep 0.05; done; {name}");
    let mut shell = Shell::open(&sandbox.hosting(true, &stubborn));
    shell.tui.send("start it");
    shell.tui.shows("It runs.");
    wait_for("the command", || {
        sandbox.work.join("ready").exists().then_some(())
    });
    shell.tui.press("\x03");
    shell.tui.shows("quitting stops it");
    shell.kill(Signal::TERM);
    wait_for("the command to be asked", || {
        sandbox.work.join("asked").exists().then_some(())
    });
    shell.kill(Signal::INT);
    // The first one would have ended with 143
    shell.ends_with(130);
    command_goes(&name);
}

/// capy asks the terminal what its keyboard can do, and this one says nothing
#[test]
fn a_signal_before_the_first_screen() {
    let sandbox = Sandbox::new(&[]);
    let mut capy = in_script(SHELL, &sandbox.capy(&[]));
    let pid_file = sandbox.path("capy.pid");
    capy.env("PID_FILE", &pid_file);
    let (_process, mut ours, _theirs) = in_terminal(capy);
    let mut output = String::new();
    read_until(&mut ours, &mut output, "\x1b[?1049h");
    kill(number(&pid_file), Signal::TERM);
    read_until(&mut ours, &mut output, "[ended with 143]");
    assert_eq!(modes(&output), [""; 0]);
}

/// Like after Ctrl+S, or over a connection that hangs: what capy draws gets stuck, and so does its loop
#[test]
fn a_terminal_that_takes_nothing_does_not_keep_capy() {
    let sandbox = Sandbox::new(&[]);
    let sleep = long_sleep();
    let mut capy = in_script(SHELL, &sandbox.hosting(false, &sleep));
    let pid_file = sandbox.path("capy.pid");
    capy.env("PID_FILE", &pid_file);
    let (_process, mut ours, theirs) = in_terminal(capy);
    let mut output = String::new();
    read_until(&mut ours, &mut output, "model");
    ours.write_all(b"start it\r").unwrap();
    command_runs(&sleep);
    // Nobody reads. It redraws for every key until the terminal is full
    wait_for("a full terminal", || {
        let _ = ours.write_all(b"x");
        let mut room = [PollFd::new(&theirs, PollFlags::OUT)];
        (poll(&mut room, Some(&Timespec::default())).unwrap() == 0).then_some(())
    });
    let pid = number(&pid_file);
    // The second one that it sees ends it
    wait_for("the command to go", || {
        kill(pid, Signal::TERM);
        (!is_running(&sleep)).then_some(())
    });
    read_until(&mut ours, &mut output, "[ended with 143]");
}

#[test]
fn a_closed_window_stops_the_command() {
    let sandbox = Sandbox::new(&[]);
    let sleep = long_sleep();
    // Without a shell, or that would have to pass the signal on
    let (mut process, mut ours, theirs) = in_terminal(sandbox.hosting(false, &sleep));
    drop(theirs);
    let mut output = String::new();
    read_until(&mut ours, &mut output, "model");
    ours.write_all(b"start it\r").unwrap();
    command_runs(&sleep);
    drop(ours);
    assert_eq!(process.ended(), Some(129));
    sandbox.assert_interrupted();
    command_goes(&sleep);
}

const F12: &str = "\x1b[24~";

impl Sandbox {
    /// The only crash report
    fn report(&self) -> PathBuf {
        let files = fs::read_dir(self.home.join("logs")).unwrap();
        let files = files.map(|file| file.unwrap().path());
        let mut reports: Vec<PathBuf> = files
            .filter(|path| path.to_string_lossy().contains("/crash-"))
            .collect();
        assert_eq!(reports.len(), 1, "{reports:?}");
        reports.remove(0)
    }

    fn assert_report(&self) -> String {
        let report = self.report();
        assert_eq!(
            report.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        let text = fs::read_to_string(&report).unwrap();
        assert!(
            text.starts_with("Read this before you send it to anybody"),
            "{text}"
        );
        for part in [
            concat!("\ncapy ", env!("CARGO_PKG_VERSION"), "\n"),
            "\nTerminal: xterm-256color\n",
            "panicked at src/ui/crash.rs:",
            ":\na test\n",
            "capy::ui::crash::test",
        ] {
            assert!(text.contains(part), "no {part:?}: {text}");
        }
        // Neither the environment nor the conversation
        for secret in ["CAPY_", "take your time", "Half of it"] {
            assert!(!text.contains(secret), "{secret:?}: {text}");
        }
        report.display().to_string()
    }
}

#[test]
fn a_panic_gives_the_terminal_back_and_the_thread_goes_on() {
    for place in ["loop", "draw", "twice"] {
        let sandbox = Sandbox::new(&[]);
        sandbox.script(&[
            json!({"events": [{"text": "Half of it"}, {"wait_for_file": sandbox.path("go")}, {"text": " and the rest."}]}),
        ]);
        let mut capy = sandbox.capy(&[]);
        capy.env("CAPY_TEST_PANIC", place);
        let mut shell = Shell::open(&capy);
        shell.tui.send("take your time");
        shell.tui.shows("Half of it");
        let id = sandbox.thread();
        shell.tui.press(F12);
        let text = shell.ends_with(101);
        let message = format!(
            "capy crashed. This is a mistake in capy. Your thread is saved.\n\
             What happened:             {}\n\
             To continue this thread:   {}\n",
            sandbox.assert_report(),
            sandbox.command(&id)
        );
        assert!(text.contains(&message), "{text}\n{message}");
        // Nothing else, like the rest of a frame
        assert!(text.trim_start().starts_with("capy crashed"), "{text}");
        sandbox.open("go");
        sandbox.tui(&["-c"]).shows("Half of it and the rest.");
    }
}

#[test]
fn a_panic_stops_the_commands_that_only_the_tui_has() {
    for place in ["loop", "twice"] {
        let sandbox = Sandbox::new(&[]);
        let sleep = long_sleep();
        let mut capy = sandbox.hosting(false, &sleep);
        capy.env("CAPY_TEST_PANIC", place);
        let mut shell = Shell::open(&capy);
        shell.tui.send("start it");
        command_runs(&sleep);
        shell.tui.press(F12);
        let text = shell.ends_with(101);
        assert!(text.contains(&sandbox.command(&sandbox.thread())), "{text}");
        command_goes(&sleep);
    }
}

#[test]
fn a_panic_beside_the_loop_leaves_the_screen_alone() {
    let sandbox = Sandbox::new(&[says("Hi.")]);
    let mut capy = sandbox.capy(&[]);
    capy.env("CAPY_TEST_PANIC", "task");
    let mut shell = Shell::open(&capy);
    shell.tui.press(F12);
    shell.tui.shows("A part of capy crashed. The report:");
    let report = PathBuf::from(sandbox.assert_report());
    shell
        .tui
        .shows(report.file_name().unwrap().to_str().unwrap());
    shell.assert_taken();
    assert!(!shell.output().contains("panicked"));
    shell.tui.send("hello");
    shell.tui.shows("Hi.");
    shell.tui.press("\x03");
    shell.ends_with(0);
}

#[test]
fn a_stop_signal_suspends_and_fg_draws_everything_again() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[
        json!({"events": [{"text": "Half of it"}, {"wait_for_file": sandbox.path("go")}, {"text": " and the rest."}]}),
    ]);
    let mut shell = Shell::open(&sandbox.capy(&[]));
    shell.tui.send("take your time");
    shell.tui.shows("Half of it");
    let id = sandbox.thread();
    shell.tui.press("a draft");
    shell.tui.shows("a draft");
    let height = |shell: &Shell| shell.tui.text().trim_end().lines().count();
    assert_eq!(height(&shell), usize::from(ROWS));
    shell.kill(Signal::TSTP);
    shell.ends_with(128 + Signal::TSTP.as_raw());

    // Meanwhile the thread goes on, and the window gets smaller
    sandbox.open("go");
    sandbox.logged("turn 1 ended", 1);
    let size = Winsize {
        ws_row: ROWS - 5,
        ws_col: COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(shell.tui.terminal.as_ref().unwrap(), size).unwrap();
    shell.tui.press("\n");
    shell.tui.shows("Half of it and the rest.");
    shell.tui.shows("a draft");
    shell.assert_taken();
    assert_eq!(height(&shell), usize::from(ROWS - 5));

    // Again, and what is typed for the shell doesn't get lost in capy
    shell.kill(Signal::TSTP);
    wait_for("the second time", || {
        (shell.output().matches("[ended with 1").count() == 2).then_some(())
    });
    assert!(modes(&shell.output()).is_empty());
    shell.tui.press("\n");
    wait_for("the third screen", || {
        (modes(&shell.output()) == MODES).then_some(())
    });
    shell.tui.shows("a draft");
    shell.tui.press("\x03");
    let text = shell.ends_with(0);
    assert!(text.contains(&sandbox.to_continue(&id)), "{text}");
}

/// Ctrl+Z in the editor that Ctrl+G opened. If capy went on, the shell would never get the terminal
#[test]
fn an_editor_that_is_suspended_takes_capy_along() {
    let sandbox = Sandbox::new(&[]);
    let editor = sandbox.path("editor.sh");
    let script =
        "echo \"[editing]\"; while [ ! -e \"$GO\" ]; do sleep 0.02; done; echo edited > \"$1\"";
    fs::write(&editor, script).unwrap();
    let mut capy = sandbox.capy(&[]);
    capy.env("GO", sandbox.path("go"));
    capy.env("VISUAL", format!("sh {}", editor.display()));
    let mut shell = Shell::open(&capy);
    shell.tui.press("a draft\x07");
    shell.tui.shows("[editing]");
    assert_eq!(settings(&shell.tui), shell.before);
    shell.tui.press("\x1a");
    shell.ends_with(128 + Signal::TSTP.as_raw());
    shell.tui.press("\n");
    sandbox.open("go");
    shell.tui.shows("edited");
    shell.assert_taken();
    shell.tui.press("\x03");
    shell.ends_with(0);
}

#[test]
fn a_signal_ends_the_editor_too() {
    let sandbox = Sandbox::new(&[]);
    let sleep = long_sleep();
    let editor = sandbox.path("editor.sh");
    fs::write(&editor, format!("exec {sleep}\n")).unwrap();
    let mut capy = sandbox.capy(&[]);
    capy.env("VISUAL", format!("sh {}", editor.display()));
    let mut shell = Shell::open(&capy);
    shell.tui.press("\x07");
    command_runs(&sleep);
    shell.kill(Signal::TERM);
    shell.ends_with(143);
    command_goes(&sleep);
}

/// The shell's `kill` wakes a suspended process with a second signal. It has no terminal then, and must not want one
#[test]
fn a_suspended_capy_can_be_ended() {
    let sandbox = Sandbox::new(&[]);
    let mut shell = Shell::open(&sandbox.capy(&[]));
    let pid = number(&shell.pid_file);
    shell.kill(Signal::TSTP);
    shell.ends_with(128 + Signal::TSTP.as_raw());
    shell.kill(Signal::TERM);
    shell.kill(Signal::CONT);
    wait_for("the end", || (!exists(pid)).then_some(()));
    assert_eq!(shell.output().matches("\x1b[?1049h").count(), 1);
}

/// As when a terminal runs capy itself. Nothing could bring it back
#[test]
fn a_stop_signal_without_a_shell_comes_back_by_itself() {
    let sandbox = Sandbox::new(&[]);
    let mut tui = sandbox.tui(&[]);
    tui.press("a draft");
    tui.shows("a draft");
    kill(tui.process.0.id().into(), Signal::TSTP);
    wait_for("the second screen", || {
        let output = tui.output.lock().unwrap();
        let output = String::from_utf8_lossy(&output);
        (output.matches("\x1b[?1049h").count() == 2).then_some(())
    });
    tui.shows("a draft");
    assert_eq!(tui.quit(), "");
}
