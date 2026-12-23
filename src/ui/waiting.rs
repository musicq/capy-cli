//! The messages that wait while a reply runs, above the input box, and how they come back into it.
//!
//! The session has them (docs/design/background-tasks.md): here is only what it last said. Up in an empty input box
//! takes the last one back. When the reply was stopped or failed the session holds them all, and they come back by
//! themselves, above whatever is in the box

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::input::Submission;
use super::theme::{ACCENT, MODEL_LABEL};
use super::{App, Sent};
use crate::attachment::Attachment;
use crate::session::{Command, ImageIn, WaitMode, WaitingMessage};
use crate::skills::truncate_description;

/// More than this many are not listed, only counted
const MAX_LISTED: usize = 5;

/// How many rows the list would like to have
pub fn height(messages: &[WaitingMessage]) -> u16 {
    match messages.len() {
        0 => 0,
        // One more for the hint
        n => n.min(MAX_LISTED) as u16 + 1,
    }
}

/// The list in `rows` rows: the last messages, and the hint if there is more than one row
pub fn lines(messages: &[WaitingMessage], width: usize, rows: usize) -> Vec<Line<'static>> {
    let shown = match rows {
        0 | 1 => rows,
        _ => rows - 1,
    };
    let hidden = messages.len().saturating_sub(shown);
    let mut queued = 0;
    let labels: Vec<String> = messages
        .iter()
        .map(|message| match (message.held, message.mode) {
            (true, _) => "not sent".to_string(),
            (_, WaitMode::Steer) => "steer".to_string(),
            (_, WaitMode::Queue) => {
                queued += 1;
                format!("queued {queued}")
            }
        })
        .collect();
    // The texts line up
    let column = labels[hidden..].iter().map(|l| l.width()).max();
    let column = column.unwrap_or(0);
    let mut lines: Vec<Line> = messages[hidden..]
        .iter()
        .zip(&labels[hidden..])
        .map(|(message, label)| {
            let room = width.saturating_sub(column + 2);
            let text = truncate_description(&message.shown, room);
            Line::from(vec![
                Span::styled(
                    format!("{label:<column$}  "),
                    Style::new().fg(ACCENT).bold(),
                ),
                Span::raw(text),
            ])
        })
        .collect();
    if rows > 1 && !messages.is_empty() {
        let more = match hidden {
            0 => String::new(),
            n => format!(" · {n} more before these"),
        };
        let hint = truncate_description(&format!("↑ edit last{more}"), width);
        lines.push(Line::styled(hint, Style::new().fg(MODEL_LABEL)));
    }
    lines
}

impl App {
    /// Up in an empty input box: the last waiting message comes back to be edited. False when none waits
    pub(super) fn take_last(&mut self) -> bool {
        let Some(last) = self.queue.last().filter(|_| self.input.is_empty()) else {
            return false;
        };
        let id = last.id;
        self.take(id);
        true
    }

    /// Bring back what the session won't send any more. Returns whether there was anything
    pub(super) fn take_held(&mut self) -> bool {
        let held = self.queue.iter().filter(|message| message.held);
        // Each goes above what is there, so the first one comes last
        let ids: Vec<u64> = held.map(|message| message.id).rev().collect();
        for id in &ids {
            self.take(*id);
        }
        !ids.is_empty()
    }

    fn take(&mut self, id: u64) {
        // Asked for once is enough
        self.queue.retain(|message| message.id != id);
        self.deliver(&Command::QueueTake { id }, Sent::Take);
    }

    pub(super) fn taken(&mut self, text: String, images: Vec<ImageIn>) {
        self.restore_message(Submission {
            text,
            images: images
                .into_iter()
                .filter_map(Attachment::from_wire)
                .collect(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: u64, mode: WaitMode, shown: &str) -> WaitingMessage {
        WaitingMessage {
            id,
            mode,
            shown: shown.to_string(),
            held: false,
        }
    }

    fn text(messages: &[WaitingMessage], width: usize, rows: usize) -> Vec<String> {
        let lines = lines(messages, width, rows);
        lines.iter().map(Line::to_string).collect()
    }

    #[test]
    fn steers_and_queued_messages_are_told_apart_and_cut_by_width() {
        let messages = [
            message(3, WaitMode::Steer, "use mp4"),
            message(1, WaitMode::Queue, "one\ntwo"),
            // Two cells each
            message(2, WaitMode::Queue, "再做一个缩略图然后删除"),
        ];
        assert_eq!(height(&messages), 4);
        let rows = text(&messages, 24, 4);
        assert_eq!(
            rows,
            [
                "steer     use mp4",
                "queued 1  one two",
                "queued 2  再做一个缩略…",
                "↑ edit last"
            ]
        );
        assert!(rows.iter().all(|row| row.width() <= 24));
    }

    #[test]
    fn the_last_ones_stay_when_there_is_no_room_for_all() {
        let messages: Vec<_> = (1..=8)
            .map(|id| message(id, WaitMode::Queue, &format!("m{id}")))
            .collect();
        assert_eq!(height(&messages), 6);
        let rows = text(&messages, 40, 6);
        assert_eq!(rows[0], "queued 4  m4");
        assert_eq!(rows[5], "↑ edit last · 3 more before these");
        assert_eq!(text(&messages, 40, 1), ["queued 8  m8"]);
        assert_eq!(text(&messages, 40, 2).len(), 2);
        assert!(text(&messages, 40, 0).is_empty());
        assert!(text(&[], 40, 0).is_empty() && height(&[]) == 0);
        // Hardly any width
        assert!(text(&messages, 3, 6).len() == 6);
    }
}
