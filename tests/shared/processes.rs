//! Finding a command that capy runs, from outside its sandbox. The command can't say which process it is: in the sandbox
//! of Linux processes have numbers of their own, and the one that `$$` gives is another process out here. So it is found
//! by its command line, which nothing else has.

use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use rustix::process::Pid;

/// A sleep nobody else has: its length names it
pub fn long_sleep() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("sleep 9{:07}.{n:04}", std::process::id())
}

/// Whether a process has the marker in its command line, be it the bash that is to start the sleep. Not for checking
/// that something runs: see [`is_asleep`]
pub fn is_running(marker: &str) -> bool {
    all().iter().any(|process| process.command.contains(marker))
}

/// Whether this [`long_sleep`] itself runs. It stays so until it ends. The bash or nohup before it can't be relied on:
/// in the moment a process becomes another program, Linux shows it without a command line
pub fn is_asleep(sleep: &str) -> bool {
    all().iter().any(|process| process.command == sleep)
}

/// Whether the process is still there. One that has ended doesn't count, though its parent hasn't waited for it yet: a
/// signal would still reach that one
#[allow(dead_code)] // Not every test program asks
pub fn exists(id: i64) -> bool {
    all().iter().any(|process| i64::from(process.id) == id)
}

/// The process that capy itself started for the command with this marker, and waits for: it leads a group of its own.
/// The program of the sandbox, bash, or what bash became
#[allow(dead_code)] // Not every test program asks
pub fn leader(marker: &str) -> Option<Pid> {
    let mut all = all().into_iter();
    let leader =
        all.find(|process| process.id == process.group && process.command.contains(marker));
    Pid::from_raw(leader?.id)
}

struct Process {
    id: i32,
    group: i32,
    command: String,
}

/// Without those that have ended and that nobody has waited for yet
fn all() -> Vec<Process> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,pgid=,stat=,command="])
        .output()
        .unwrap();
    let output = String::from_utf8_lossy(&output.stdout);
    let processes = output.lines().filter_map(|line| {
        let (id, rest) = line.trim_start().split_once(' ')?;
        let (group, rest) = rest.trim_start().split_once(' ')?;
        let (state, command) = rest.trim_start().split_once(' ')?;
        (!state.starts_with('Z')).then_some(Process {
            id: id.parse().ok()?,
            group: group.parse().ok()?,
            command: command.trim().to_string(),
        })
    });
    processes.collect()
}
