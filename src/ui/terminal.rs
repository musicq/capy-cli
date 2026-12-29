//! What the TUI's loop waits for: the terminal's events, news from the session, or time.
//!
//! crossterm's reading calls block their thread, and nothing else could wake it. So a task of its own reads the
//! terminal through crossterm's EventStream, and the loop waits for that task and for the client at once.

use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::time::{Duration, Instant};

use futures_core::Stream;
use ratatui::crossterm::event::{Event, EventStream};
use tokio::signal::unix::Signal;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

use super::crash;
use crate::client::Client;
use crate::signals;

/// A reader that takes this long to stop won't
const STUCK: Duration = Duration::from_secs(1);

/// Why the loop woke up
pub enum Next {
    Terminal(io::Result<Event>),
    /// The client has something new, or something else that works for the App
    News,
    Timeout,
    /// Another thread has panicked
    Panic,
    /// Somebody wants this process to end
    Signal,
    /// Somebody wants it to stop until it is continued
    Stop,
    /// The terminal is gone
    Closed,
}

/// The terminal's events. Only one at a time: they all read the same terminal
pub struct TerminalEvents {
    events: mpsc::UnboundedReceiver<io::Result<Event>>,
    reader: JoinHandle<()>,
    /// See [`super::screen::stops`]
    stops: Signal,
}

impl TerminalEvents {
    pub fn start(runtime: &tokio::runtime::Handle, stops: Signal) -> Self {
        let (sender, events) = mpsc::unbounded_channel();
        let mut stream = EventStream::new();
        let reader = runtime.spawn(async move {
            while let Some(event) = poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await {
                if sender.send(event).is_err() {
                    break;
                }
            }
        });
        Self {
            events,
            reader,
            stops,
        }
    }

    /// Wait for whatever comes first. News, of the session or told to the other one, only counts from `news_from` on;
    /// `timeout` None waits without end
    pub async fn next(
        &mut self,
        (client, others): (&Client, &Notify),
        news_from: Instant,
        timeout: Option<Duration>,
    ) -> Next {
        let news = async {
            tokio::time::sleep_until(news_from.into()).await;
            tokio::select! {
                () = client.changed() => {}
                () = others.notified() => {}
            }
        };
        let time = async {
            match timeout {
                Some(timeout) => tokio::time::sleep(timeout).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = signals::wait() => Next::Signal,
            _ = self.stops.recv() => Next::Stop,
            // Then the user
            event = self.events.recv() => event.map_or(Next::Closed, Next::Terminal),
            () = crash::wait() => Next::Panic,
            () = news => Next::News,
            () = time => Next::Timeout,
        }
    }

    /// Stop reading the terminal. When this returns nothing here takes its input any more
    pub fn stop(self, runtime: &tokio::runtime::Runtime) {
        self.reader.abort();
        // When the terminal is gone, crossterm reads its end again and again and never comes back
        let ended = async { tokio::time::timeout(STUCK, self.reader).await };
        let _ = runtime.block_on(ended);
    }
}
