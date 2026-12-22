//! The daemon's log, `logs/daemon.log`: one line per event with the time, level, thread, pid and message (section
//! 1.6). Every daemon appends to the same file; a line is one write, so they don't mix.
//!
//! It holds what happened, sizes and error texts. Never the conversation, tool output, headers or the environment.
//! Only capy's own events are logged: the HTTP and MCP crates' would include such things.

use std::fmt;
use std::fs::{self, File};
use std::io;
use std::sync::Mutex;

use tracing::level_filters::LevelFilter;
use tracing::{Event, Subscriber};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::time::{FormatTime, SystemTime};
use tracing_subscriber::fmt::{FmtContext, FormattedFields};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

use crate::paths::{self, Home};
use crate::thread::ThreadId;

/// A log over this size is moved to daemon.log.1 by the next daemon that starts
const ROTATE: u64 = 5 * 1024 * 1024;

/// The log file, opened for appending
pub fn open(home: &Home) -> io::Result<File> {
    home.ensure_private_dir(&home.logs_dir())?;
    let path = home.daemon_log();
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > ROTATE) {
        // Daemons that have it open go on writing to the old one
        let _ = fs::rename(&path, path.with_extension("log.1"));
    }
    paths::open_append_private(&path)
}

/// Send this process's log lines to the file, and panics too. `CAPY_LOG` sets the level (default `info`)
pub fn init(home: &Home, thread: ThreadId) -> io::Result<()> {
    let file = open(home)?;
    let level = std::env::var("CAPY_LOG")
        .ok()
        .and_then(|level| level.parse().ok())
        .unwrap_or(LevelFilter::INFO);
    let lines = tracing_subscriber::fmt::layer()
        .event_format(Line {
            thread: thread.short(),
        })
        .with_ansi(false)
        .with_writer(Mutex::new(file));
    let _ = tracing_subscriber::registry()
        .with(lines)
        .with(Targets::new().with_target("capy", level))
        .try_init();
    // The panicking task is lost, not the process: a connection or an agent run ends, and a session that panics
    // ends the daemon (see supervise)
    std::panic::set_hook(Box::new(|panic| tracing::error!("panic: {panic}")));
    Ok(())
}

struct Line {
    thread: String,
}

impl<S, N> FormatEvent<S, N> for Line
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        context: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        SystemTime.format_time(&mut writer)?;
        let level = event.metadata().level();
        write!(
            writer,
            " {level:>5} {} {} ",
            self.thread,
            std::process::id()
        )?;
        // A message with newlines (a panic) stays one line
        let mut message = String::new();
        let mut fields = FormattedFields::<N>::new(String::new());
        context.format_fields(fields.as_writer(), event)?;
        message.push_str(&fields.fields.replace('\n', " ⏎ "));
        writeln!(writer, "{message}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_big_log_is_moved_aside() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path().join("h"));
        drop(open(&home).unwrap());
        let old = home.logs_dir().join("daemon.log.1");
        File::options()
            .write(true)
            .open(home.daemon_log())
            .unwrap()
            .set_len(ROTATE + 1)
            .unwrap();
        assert!(!old.exists());
        let file = open(&home).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 0);
        assert!(old.exists());
        #[cfg(unix)]
        assert_eq!(paths::tests::mode(&home.daemon_log()), 0o600);
    }
}
