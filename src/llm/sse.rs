//! Line-by-line SSE (Server-Sent Events) parsing, shared by both adapters.
//!
//! A streamed reply is text, one line at a time:
//!
//! ```text
//! data: {"choices": [...]}      <- the data of one event
//!                               <- empty line = end of this event
//! : keep-alive                  <- lines starting with a colon are comments, ignored
//! event: message_stop           <- event name (Anthropic sends it; it's in the data too, so we ignore it)
//! ```
//!
//! The network delivers bytes in chunks; a chunk may hold half a line, or split a multi-byte character in the middle,
//! so we collect bytes first and only decode UTF-8 once we have a whole line

/// Feed bytes in, get the data of complete events out
#[derive(Default)]
pub struct SseParser {
    /// Bytes that don't make a whole line yet
    buf: Vec<u8>,
    /// The data received so far for the current event (an event can have several data lines, joined with \n)
    data: String,
    /// Whether the current event has any data line
    has_data: bool,
}

impl SseParser {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = self.buf.iter().position(|&b| b == b'\n') {
            // drain takes this line (including the \n) out of buf
            let raw: Vec<u8> = self.buf.drain(..=end).collect();
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end_matches(['\n', '\r']);

            if line.is_empty() {
                // Empty line: one event ends
                if self.has_data {
                    events.push(std::mem::take(&mut self.data));
                    self.has_data = false;
                }
            } else if let Some(value) = line.strip_prefix("data:") {
                if self.has_data {
                    self.data.push('\n');
                }
                // The single space after the colon is not part of the content
                self.data.push_str(value.strip_prefix(' ').unwrap_or(value));
                self.has_data = true;
            }
            // Other lines (comments, event:, id:) aren't needed
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_events_across_chunks() {
        let mut parser = SseParser::default();
        // Chinese on purpose: each character is 3 bytes in UTF-8
        let text = "data: 你好\r\n\r\n: ping\n\nevent: x\ndata: a\ndata: b\n\n";
        let mut events = Vec::new();
        // Feed it one byte at a time: the Chinese characters get split in the middle
        for byte in text.as_bytes() {
            events.extend(parser.push(&[*byte]));
        }
        assert_eq!(events, ["你好", "a\nb"]);
    }
}
