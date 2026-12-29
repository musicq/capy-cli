//! Killing a process group so that nothing of it is left.
//!
//! One SIGKILL isn't enough on macOS: it misses a child that is being forked in that moment. In 1,600 tries with nothing
//! but a shell that starts programs, 128 left one running. So the group gets another one when its leader has exited: what
//! the leader was starting is there by then. The leader must not have been waited for yet. Until then the kernel gives its
//! id, which is the group's too, to nobody else.

use std::process::Child;
use std::time::{Duration, Instant};

use rustix::io::Errno;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};

/// How long a process that has to end now waits for those that it killed
pub const REST: Duration = Duration::from_millis(100);
/// How often to look whether a leader has exited
const LOOK: Duration = Duration::from_millis(1);

/// The group that this process leads
pub fn of(leader: u32) -> Option<Pid> {
    Pid::from_raw(leader.try_into().ok()?)
}

pub fn kill(group: Pid) {
    // Fails when all of it has exited already
    let _ = kill_process_group(group, Signal::KILL);
}

/// Whether the leader has exited. It can still be waited for afterwards. An error: somebody has done that already
pub fn has_exited(leader: Pid) -> Result<bool, Errno> {
    look(leader, WaitIdOptions::NOHANG)
}

fn look(leader: Pid, how: WaitIdOptions) -> Result<bool, Errno> {
    let how = how | WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    let status = rustix::io::retry_on_intr(|| waitid(WaitId::Pid(leader), how))?;
    Ok(status.is_some())
}

/// For one that was killed: wait until its leader has exited, and kill what the first signal missed
pub fn kill_rest(group: Pid) {
    signal_rest(group, Signal::KILL);
}

fn signal_rest(group: Pid, signal: Signal) {
    if look(group, WaitIdOptions::empty()).is_ok() {
        let _ = kill_process_group(group, signal);
    }
}

/// The same for several, but not for longer than this
pub fn kill_rest_within(groups: &[Pid], limit: Duration) {
    let until = Instant::now() + limit;
    for &group in groups {
        while has_exited(group) == Ok(false) && Instant::now() < until {
            std::thread::sleep(LOOK);
        }
        if has_exited(group) == Ok(true) {
            kill(group);
        }
    }
}

/// Kill a program and all that it started, and wait for it
pub fn end(child: &mut Child) {
    if let Some(group) = of(child.id()) {
        kill(group);
        // One that leads no group
        let _ = child.kill();
        kill_rest(group);
    }
    let _ = child.wait();
}

/// The same with SIGTERM, for one that ends by it and clears something away before
pub fn stop(child: &mut Child) {
    if let Some(group) = of(child.id()) {
        let _ = kill_process_group(group, Signal::TERM);
        signal_rest(group, Signal::TERM);
    }
    let _ = child.wait();
}

#[cfg(test)]
pub mod tests {
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    use super::*;
    use crate::shell::tests::{eventually, is_asleep, is_running, long_sleep};

    /// A program that comes into the group after it was killed, as a child does that the signal missed. So this doesn't
    /// need the luck that the real case does
    pub struct Late {
        sleep: String,
        child: Child,
    }

    impl Late {
        pub fn join(group: Pid) -> Self {
            eventually("the leader has exited", || has_exited(group) == Ok(true));
            let sleep = long_sleep();
            let (program, time) = sleep.split_once(' ').unwrap();
            let mut late = Command::new(program);
            late.arg(time).process_group(group.as_raw_nonzero().get());
            late.stdin(Stdio::null()).stdout(Stdio::null());
            let child = crate::start::spawn(late.stderr(Stdio::null())).unwrap();
            let late = Self { sleep, child };
            eventually("it runs", || is_asleep(&late.sleep));
            late
        }

        pub fn assert_killed(self) {
            eventually("the late one is gone", || !is_running(&self.sleep));
        }
    }

    impl Drop for Late {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn leader() -> (Child, Pid) {
        let mut sleep = Command::new("sleep");
        let child = crate::start::spawn(sleep.arg("1000").process_group(0)).unwrap();
        let group = of(child.id()).unwrap();
        (child, group)
    }

    #[test]
    fn what_the_first_signal_missed_gets_the_second() {
        for how in 0..5 {
            let (mut child, group) = leader();
            assert_eq!(has_exited(group), Ok(false));
            kill(group);
            let late = Late::join(group);
            match how {
                0 => kill_rest(group),
                1 => kill_rest_within(&[group], Duration::from_secs(60)),
                2 => signal_rest(group, Signal::TERM),
                3 => stop(&mut child),
                _ => end(&mut child),
            }
            late.assert_killed();
            child.wait().unwrap();
            // Its id is free now, and may be somebody else's
            assert_eq!(has_exited(group), Err(Errno::CHILD));
        }
    }

    #[test]
    fn a_leader_that_stays_is_waited_for_no_longer_than_allowed() {
        let (mut child, group) = leader();
        kill_rest_within(&[group], Duration::from_millis(20));
        assert_eq!(has_exited(group), Ok(false));
        end(&mut child);
    }
}
