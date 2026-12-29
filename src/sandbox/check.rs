//! For `capy doctor`: whether commands really run in the sandbox here, and if not, what the program behind it says. It
//! changes nothing and waits for nothing longer than it is told to.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use super::{Facts, Settings};

/// How commands are held back
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checked {
    /// A command ran in it. `help`: what it doesn't cover
    Works {
        by: &'static str,
        help: Option<&'static str>,
    },
    /// `enabled = false` in `sandbox.toml`
    Off,
    /// capy runs in a sandbox itself
    Inside,
    Broken {
        reason: String,
        help: Option<&'static str>,
    },
}

/// The second: what is wrong with `sandbox.toml`
pub fn check(cwd: &Path, facts: Facts, limit: Duration) -> (Checked, Option<String>) {
    let capy = facts.capy.first();
    let settings = capy.map_or_else(Settings::default, |capy| Settings::load(capy));
    let checked = match settings.enabled {
        true => system(cwd, facts, limit),
        false => Checked::Off,
    };
    (checked, settings.problem)
}

/// bash with the profile that the model's commands would get here
#[cfg(target_os = "macos")]
fn system(cwd: &Path, facts: Facts, limit: Duration) -> Checked {
    use std::os::unix::process::CommandExt;

    use super::{Sandbox, System, Way, macos};

    let sandbox = Sandbox::with_system(cwd, facts, System::Works(Way::Seatbelt));
    let mut bash = sandbox.plan().command("bash");
    // $BASH_ENV would be a script of the user's
    bash.args(["-c", ":"])
        .env_remove("BASH_ENV")
        .current_dir(cwd)
        .process_group(0);
    match run_within(bash, limit) {
        Ok(_) => Checked::Works {
            by: "sandbox-exec",
            help: None,
        },
        Err(reason) if macos::is_inside(&reason) => Checked::Inside,
        Err(reason) => Checked::Broken {
            reason: format!("sandbox-exec {reason}"),
            help: None,
        },
    }
}

/// The same trial as when capy starts. Not with the rules for this folder: for those capy makes folders and files
#[cfg(target_os = "linux")]
fn system(_: &Path, _: Facts, limit: Duration) -> Checked {
    use super::{WEAK, linux};

    let mut said = Vec::new();
    match linux::find_within(limit, &mut said) {
        Ok(way) => Checked::Works {
            by: way.name(),
            help: (!way.covers_sockets()).then_some(WEAK),
        },
        Err(missing) => {
            said.insert(0, missing.reason.to_string());
            Checked::Broken {
                reason: said.join("; "),
                help: Some(missing.help),
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn system(_: &Path, _: Facts, _: Duration) -> Checked {
    Checked::Broken {
        reason: "capy has none for this system".into(),
        help: None,
    }
}

/// Run a program that says little to its end, and return what it printed. The error is what to say after its name. One
/// that takes longer than `limit` is killed with all it started, so it has to lead a process group
pub fn run_within(mut command: Command, limit: Duration) -> Result<String, String> {
    // macOS makes a pipe first and then says that programs don't inherit it. One that is started in between by another
    // thread does, and as long as that runs, this pipe has no end
    static STARTS: Mutex<()> = Mutex::new(());
    let deadline = Instant::now() + limit;
    let start = || -> io::Result<_> {
        let _one_at_a_time = STARTS.lock().unwrap_or_else(PoisonError::into_inner);
        let (read, write) = io::pipe()?;
        command
            .stdin(Stdio::null())
            .stdout(write.try_clone()?)
            .stderr(write);
        let child = command.spawn()?;
        // It has this process's copies of the pipe's end, and reading would never be over
        drop(command);
        Ok((read, child))
    };
    let (read, mut child) = start().map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => "isn't there".to_string(),
        _ => format!("doesn't start ({e})"),
    })?;
    let (send, printed) = mpsc::channel();
    // A pipe can't be read with a time limit, but a channel can
    thread::spawn(move || {
        let mut text = Vec::new();
        let _ = read.take(64 * 1024).read_to_end(&mut text);
        let _ = send.send(text);
    });
    let text = printed.recv_timeout(limit);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) if text.is_ok() => break Some(status),
            Ok(None) if text.is_ok() && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            _ => break None,
        }
    };
    let Some(status) = status else {
        let group = i32::try_from(child.id())
            .ok()
            .and_then(rustix::process::Pid::from_raw);
        if let Some(group) = group {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = child.kill();
        let _ = child.wait();
        return Err("doesn't answer".into());
    };
    let text = String::from_utf8_lossy(&text.unwrap_or_default()).into_owned();
    match status.success() {
        true => Ok(text),
        false if text.trim().is_empty() => Err(format!("fails ({status})")),
        false => Err(format!("fails: {}", text.trim())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).process_group(0);
        command
    }

    const LONG: Duration = Duration::from_secs(60);

    #[test]
    fn what_a_program_says_is_told_whatever_happens_to_it() {
        assert_eq!(
            run_within(sh("echo hi; echo there >&2"), LONG).unwrap(),
            "hi\nthere\n"
        );
        let error = run_within(sh("echo no such luck >&2; exit 3"), LONG).unwrap_err();
        assert_eq!(error, "fails: no such luck");
        let error = run_within(sh("exit 3"), LONG).unwrap_err();
        assert!(error.starts_with("fails (exit status: 3"), "{error}");
        let error = run_within(Command::new("/nowhere/git"), LONG).unwrap_err();
        assert_eq!(error, "isn't there");
    }

    #[test]
    fn one_that_doesnt_answer_is_ended_with_what_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pid");
        // The shell waits for its own child, which would stay if only the shell was killed
        let script = format!(
            "sleep 600 & echo $! > '{0}.new'; mv '{0}.new' '{0}'; wait",
            file.display()
        );
        // Longer than a shell needs to get there
        let error = run_within(sh(&script), Duration::from_secs(2)).unwrap_err();
        assert_eq!(error, "doesn't answer");
        let pid = std::fs::read_to_string(&file).unwrap();
        let pid = rustix::process::Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        let deadline = Instant::now() + LONG;
        while rustix::process::test_kill_process(pid).is_ok() {
            assert!(Instant::now() < deadline, "it is still there");
            thread::sleep(Duration::from_millis(10));
        }
    }
}
