//! However the TUI ends, the terminal is as it was before (docs/design/production.md, section 3).
//!
//! capy runs under a shell here, as it does for users: the shell keeps the terminal when capy is gone, and says how it
//! ended.

use rustix::termios::{LocalModes, tcgetattr};

use super::*;

/// Runs a command as an interactive shell does: in a process group of its own that has the terminal
const SHELL: &str = r#"set -m
"$@"
echo "[ended with $?]"
read line"#;

/// Turned on while the TUI runs: the alternate screen, the mouse, paste
const MODES: [&str; 5] = ["?1049", "?1000", "?1003", "?1006", "?2004"];

/// A TUI under a shell
struct Shell {
    tui: Tui,
    /// The terminal's settings before capy changed them
    before: String,
}

impl Shell {
    fn start(capy: &Command) -> Self {
        // A program that changes nothing shows what a new terminal has
        let mut other = Command::new("cat");
        other.env_clear();
        let before = settings(&Tui::start(other));
        Self {
            tui: Tui::start(in_script(SHELL, capy)),
            before,
        }
    }

    /// Once it has drawn its first screen
    fn open(capy: &Command) -> Self {
        let mut shell = Self::start(capy);
        shell.tui.shows("switch model");
        shell.assert_taken();
        shell
    }

    /// How often this was written so far
    fn wrote(&self, what: &str) -> usize {
        String::from_utf8_lossy(&self.tui.output.lock().unwrap())
            .matches(what)
            .count()
    }

    /// The modes that are on
    fn modes(&self) -> Vec<&str> {
        let is_on = |mode: &&str| {
            let [on, off] = ['h', 'l'].map(|end| self.wrote(&format!("\x1b[{mode}{end}")));
            assert!(on == off || on == off + 1, "{mode}: {on} and {off}");
            on > off
        };
        MODES.into_iter().filter(is_on).collect()
    }

    fn assert_taken(&self) {
        assert_ne!(settings(&self.tui), self.before);
        assert_eq!(self.modes(), MODES);
    }

    /// Wait until the shell says that capy ended like this, and look at the terminal. What is on it
    fn ends_with(&mut self, code: i32) -> String {
        self.tui.shows(&format!("[ended with {code}]"));
        assert_eq!(settings(&self.tui), self.before);
        assert_eq!(self.modes(), [""; 0]);
        // The cursor may have been hidden, and the pointer a hand
        assert!(self.wrote("\x1b[?25h") > 0 && self.wrote("\x1b]22;\x1b\\") > 0);
        self.tui.text()
    }
}

/// A shell script that gets the command as its arguments, and the same environment and directory
fn in_script(script: &str, capy: &Command) -> Command {
    let mut shell = Command::new("sh");
    shell.args(["-c", script, "sh"]);
    shell.arg(capy.get_program()).args(capy.get_args());
    shell
        .env_clear()
        .current_dir(capy.get_current_dir().unwrap());
    for (name, value) in capy.get_envs() {
        shell.env(name, value.unwrap());
    }
    shell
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
        let line = "capy: the TUI needs a terminal. For scripts there is capy -p\n[2]";
        assert_eq!(said, [line; 3].join("\n"));
    }
    assert!(!sandbox.home.exists());
}

/// stdin, stdout and both are something else
const WITHOUT: &str = r#""$@" < /dev/null; echo "[$?]"
"$@" > /dev/null; echo "[$?]"
"$@" < /dev/null > /dev/null; echo "[$?]""#;
