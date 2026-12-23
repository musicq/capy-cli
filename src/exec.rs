//! Becoming another program in the same process: a daemon that switches versions (daemon/upgrade.rs) and a TUI that
//! restarts (ui/restart.rs).
//!
//! Not with `Command::exec`: that one resets SIGPIPE to its default before it tries. When it fails, this process goes
//! on with a signal that ends it the next time the other side of a pipe or socket hangs up.

use std::convert::Infallible;
use std::ffi::{CString, OsString};
use std::io;
use std::os::unix::ffi::OsStringExt;

/// The command line in the form exec takes. The first one is the executable's path
pub fn arguments(args: Vec<OsString>) -> io::Result<Vec<CString>> {
    args.into_iter()
        .map(|arg| CString::new(arg.into_vec()).map_err(io::Error::from))
        .collect()
}

/// Only returns if it failed, and then nothing has changed
pub fn execv(args: &[CString]) -> io::Result<Infallible> {
    let exe = args
        .first()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    nix::unistd::execv(exe, args).map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn a_failed_exec_leaves_broken_pipes_harmless() {
        let args = arguments(vec!["/nowhere/capy".into(), "attach".into()]).unwrap();
        let error = match execv(&args) {
            Ok(never) => match never {},
            Err(e) => e,
        };
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        // With SIGPIPE at its default this would end the test process
        let (reader, mut writer) = io::pipe().unwrap();
        drop(reader);
        // A test that starts a process right now has a copy of the reader until its exec
        let deadline = Instant::now() + Duration::from_secs(10);
        let error = loop {
            match writer.write_all(b"hello") {
                Err(e) => break e,
                Ok(()) => assert!(Instant::now() < deadline, "somebody reads"),
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }
}
