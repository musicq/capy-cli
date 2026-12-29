//! Starting other programs, one at a time.
//!
//! macOS can't make a pipe that programs don't inherit: it makes one, and std then says so in a second call. A program that
//! another thread starts in between gets the pipe too, and whoever reads the pipe to its end waits for that program,
//! which may be a server that runs for days. Go has the same problem and the same answer (`syscall.ForkLock`).
//!
//! So everything in capy that starts a program does it through here. Linux makes such a pipe in one call, and the lock
//! costs nothing there.

use std::io;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, PoisonError};

static STARTS: Mutex<()> = Mutex::new(());

/// Make pipes for a program and start it in here, while no other one starts. Not for waiting: all the others would wait too.
/// It takes a closure and gives out no guard, so that nobody can hold the lock over an `await`. A start in a start hangs
pub fn alone<T>(start: impl FnOnce() -> T) -> T {
    let _one = STARTS.lock().unwrap_or_else(PoisonError::into_inner);
    start()
}

/// [`Command::spawn`]
pub fn spawn(command: &mut Command) -> io::Result<Child> {
    alone(|| command.spawn())
}

/// [`Command::output`], with nothing on stdin
pub fn output(command: &mut Command) -> io::Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    spawn(command)?.wait_with_output()
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// One thread starts programs that stay, others start some that end at once and read what they say to its end
    #[test]
    fn no_program_has_the_pipe_of_another_one() {
        let (send, read) = mpsc::channel();
        let mut stay = Vec::new();
        for _ in 0..4 {
            let send = send.clone();
            std::thread::spawn(move || {
                for _ in 0..50 {
                    let mut quick =
                        spawn(Command::new("/bin/echo").arg("x").stdout(Stdio::piped()));
                    let quick = quick.as_mut().unwrap();
                    let mut said = String::new();
                    let mut pipe = quick.stdout.take().unwrap();
                    pipe.read_to_string(&mut said).unwrap();
                    quick.wait().unwrap();
                    send.send(said).unwrap();
                }
            });
        }
        drop(send);
        for _ in 0..50 {
            let child = spawn(Command::new("/bin/sleep").arg("600").stdin(Stdio::null()));
            stay.push(child.unwrap());
        }
        let mut problem = None;
        for _ in 0..200 {
            // Much longer than an echo needs. With a pipe that a sleep has too, it would be ten minutes
            match read.recv_timeout(Duration::from_secs(60)) {
                Ok(said) => assert_eq!(said, "x\n"),
                Err(e) => problem = Some(e),
            }
            if problem.is_some() {
                break;
            }
        }
        for child in &mut stay {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert_eq!(problem, None);
    }
}
