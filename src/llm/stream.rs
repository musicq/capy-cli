//! What an adapter outputs: a sequence of events.

use anyhow::anyhow;
use tokio::sync::mpsc;

use super::types::{AssistantMessage, Usage};

/// Events sent by an adapter. The delta events are only for live display in the UI;
/// there is always a final Done carrying the assembled reply, which the agent stores in the history, so nobody has to assemble deltas
#[derive(Debug)]
pub enum StreamEvent {
    /// A small piece of new text
    TextDelta(String),
    /// A small piece of new thinking. The UI only uses it to know "thinking" is happening and doesn't show the content;
    /// the content stays: the adapter tests use it to check the parsing, and showing it later won't need adapter changes.
    /// allow instead of expect: the tests read it, so in a test build the warning never fires
    ThinkingDelta(
        #[allow(dead_code, reason = "the UI doesn't show thinking content for now")] String,
    ),
    /// A tool call has started (its arguments are still on the way, and can be long when writing a file)
    ToolCallStart { name: String },
    /// Token usage delta for the current request, emitted as soon as the server reports it
    Usage(Usage),
    /// The last event, carrying the assembled reply
    Done(AssistantMessage),
}

type Item = anyhow::Result<StreamEvent>;

/// Wraps a tokio mpsc receiver. The adapter sends events to EventSender from a background task,
/// and the layer above takes them out here one by one. Switching to futures::Stream later only touches this file
pub struct EventStream {
    rx: mpsc::Receiver<Item>,
}

/// The sending half, used by adapters
pub struct EventSender {
    tx: mpsc::Sender<Item>,
}

impl EventStream {
    /// Create a sender and an EventStream
    pub fn channel() -> (EventSender, EventStream) {
        let (tx, rx) = mpsc::channel(64);
        (EventSender { tx }, EventStream { rx })
    }

    /// The next event. None means the background task has finished and all senders are gone
    pub async fn next(&mut self) -> Option<Item> {
        self.rx.recv().await
    }
}

impl EventSender {
    /// Send an event. Returns an error when nobody is listening any more (the EventStream was dropped, e.g. the user cancelled);
    /// the adapter stops when it sees the error, with no need to keep reading the network
    pub async fn send(&self, event: StreamEvent) -> anyhow::Result<()> {
        self.tx
            .send(Ok(event))
            .await
            .map_err(|_| anyhow!("no receiver"))
    }

    /// Resolves once the EventStream is gone, so an adapter that is waiting (not sending) can stop too
    pub async fn closed(&self) {
        self.tx.closed().await
    }

    /// Report an error. Ignored if nobody is listening any more
    pub async fn error(&self, error: anyhow::Error) {
        let _ = self.tx.send(Err(error)).await;
    }
}
