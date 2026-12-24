//! The line above the input box while the provider is busy or out of reach, and capy waits to ask it again.

use std::time::Duration;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::theme::{MODEL_LABEL, WARNING};
use crate::llm::{RetryInfo, Until, in_words};
use crate::skills::truncate_description;

/// What the session last said about it
#[derive(Debug, Clone)]
pub struct Retry {
    info: RetryInfo,
    until: Until,
}

/// What the line shows: it is drawn again when this changes
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    reason: String,
    /// None: the next try runs
    wait: Option<String>,
    count: String,
}

impl Retry {
    pub fn new(info: RetryInfo) -> Self {
        let until = Until::after(info.wait());
        Self { info, until }
    }

    pub fn shown(&self) -> Shown {
        let left = self.until.left();
        Shown {
            reason: self.info.reason.clone(),
            wait: (!left.is_zero()).then(|| in_words(left)),
            count: format!(" ({} of {})", self.info.attempt, self.info.of),
        }
    }

    /// How long until the line changes by itself
    pub fn next_second(&self) -> Option<Duration> {
        let left = self.until.left();
        let part = left.subsec_nanos();
        match (left.is_zero(), part) {
            (true, _) => None,
            (_, 0) => Some(Duration::from_secs(1)),
            _ => Some(Duration::from_nanos(part.into())),
        }
    }
}

impl Shown {
    /// As much of it as fits: what is wrong and how long it takes matter most
    pub fn line(&self, width: usize) -> Line<'static> {
        let next = match &self.wait {
            Some(wait) => format!(" · next try in {wait}"),
            None => " · trying again".to_string(),
        };
        let short = match &self.wait {
            Some(wait) => format!(" · {wait}"),
            None => " · trying".to_string(),
        };
        let stops = " · Esc stops";
        let reason = format!("⚠ {}", self.reason);
        let rests = [
            format!("{next}{}{stops}", self.count),
            format!("{next}{stops}"),
            next,
            short.clone(),
        ];
        let fits = |rest: &String| reason.width() + rest.width() <= width;
        let (reason, rest) = match rests.into_iter().find(fits) {
            Some(rest) => (reason, rest),
            None => {
                let room = width.saturating_sub(short.width());
                match room {
                    0..8 => (truncate_description(&reason, width), String::new()),
                    _ => (truncate_description(&reason, room), short),
                }
            }
        };
        Line::from(vec![
            Span::styled(reason, Style::new().fg(WARNING)),
            Span::styled(rest, Style::new().fg(MODEL_LABEL)),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn retry(wait_ms: u64) -> Retry {
        Retry::new(RetryInfo {
            reason: "Claude is overloaded".into(),
            wait_ms,
            attempt: 3,
            of: 10,
        })
    }

    #[test]
    fn it_says_as_much_as_fits() {
        let shown = Shown {
            reason: "Claude is overloaded".into(),
            wait: Some("10 s".into()),
            count: " (3 of 10)".into(),
        };
        for (width, text) in [
            (
                80,
                "⚠ Claude is overloaded · next try in 10 s (3 of 10) · Esc stops",
            ),
            (62, "⚠ Claude is overloaded · next try in 10 s · Esc stops"),
            (45, "⚠ Claude is overloaded · next try in 10 s"),
            (30, "⚠ Claude is overloaded · 10 s"),
            (20, "⚠ Claude is… · 10 s"),
            (10, "⚠ Claude…"),
            (0, ""),
        ] {
            let line = shown.line(width);
            assert!(line.width() <= width, "{line}");
            assert_eq!(line.to_string(), text, "{width}");
        }
    }

    #[test]
    fn at_the_end_of_the_wait_it_tries() {
        let long = retry(3_600_000);
        assert!(long.shown().wait.is_some());
        assert!(long.next_second().unwrap() <= Duration::from_secs(1));
        let over = retry(0);
        assert_eq!(over.next_second(), None);
        assert_eq!(
            over.shown().line(80).to_string(),
            "⚠ Claude is overloaded · trying again (3 of 10) · Esc stops"
        );
    }
}
