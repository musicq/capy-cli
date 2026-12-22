//! What the TUI shows about updates (design section 6): the watcher's news, and the label `↑ 0.4.0` next to the model
//! label on the input box's bottom border. A click on it, like `/update`, restarts into that version (restart.rs).
//!
//! The label stays until the restart, and only a version that is installed and waiting gets one. Everything else (a
//! version somebody has to install by hand) is one line of text

use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::widgets::Widget;
use semver::Version;
use unicode_width::UnicodeWidthStr;

use super::theme::{ACCENT, UPDATE_LABEL};
use crate::update::{self, Context, InstallKind, Notice};

/// How long the event loop sleeps at most: until the first check has answered, and after that. The watcher itself
/// looks only once a minute
const WAKE_FIRST: Duration = Duration::from_millis(500);
const WAKE: Duration = Duration::from_secs(5);

/// The update state of one TUI
#[derive(Default)]
pub struct Updates {
    /// How this capy is installed. Read once at start: later its own version directory may be gone. None in tests
    /// that aren't about updates, and without a home directory
    ctx: Option<Arc<Context>>,
    news: Option<Receiver<Option<Notice>>>,
    /// The first check has answered
    answered: bool,
    /// The version on the label
    ready: Option<Version>,
    /// What the user was already told, so each piece of news is one toast
    told: Option<Notice>,
    /// Where the label was last drawn. Empty = not shown now
    area: Rect,
    hovered: bool,
    /// The left button was pressed on the label. Only a click if it's still on the label when released
    pressed: bool,
}

impl Updates {
    pub fn new(ctx: Option<Context>, runtime: &tokio::runtime::Handle) -> Self {
        let ctx = ctx.map(Arc::new);
        let news = ctx
            .clone()
            .and_then(|ctx| update::spawn_watcher(ctx, runtime));
        Self {
            ctx,
            news,
            ..Self::default()
        }
    }

    /// News given by the test instead of a watcher
    #[cfg(test)]
    pub fn with_news(ctx: Context, news: Receiver<Option<Notice>>) -> Self {
        Self {
            ctx: Some(Arc::new(ctx)),
            news: Some(news),
            ..Self::default()
        }
    }

    pub fn context(&self) -> Option<&Context> {
        self.ctx.as_deref()
    }

    /// The version a restart would switch to right now. Asks the disk, not the label: another capy may have moved
    /// `current` since, and `/update` works without background checks too
    pub fn staged(&self) -> Option<Version> {
        update::staged(self.context()?)
    }

    /// Why `/update` has nothing to do
    pub fn nothing_staged(&self) -> String {
        match self.context().map(|ctx| &ctx.kind) {
            Some(InstallKind::Managed) | None => {
                "No update is ready. To look for one now, run `capy update --check`".to_string()
            }
            Some(kind) => format!("/update can't update this capy: {}", kind.hint()),
        }
    }

    /// Take in the watcher's news. Returns whether there was any, and what the user hasn't been told yet
    pub fn receive(&mut self) -> (bool, Option<Notice>) {
        let (mut received, mut tell) = (false, None);
        while let Some(news) = &self.news {
            match news.try_recv() {
                Ok(notice) => {
                    received = true;
                    self.answered = true;
                    self.ready = match &notice {
                        Some(Notice::Staged(version)) => Some(version.clone()),
                        _ => None,
                    };
                    if notice.is_some() && notice != self.told {
                        self.told = notice.clone();
                        tell = notice;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => self.news = None,
            }
        }
        (received, tell)
    }

    /// The longest the event loop may sleep and still show news in time. None: there won't be any
    pub fn next_wakeup(&self) -> Option<Duration> {
        self.news.as_ref()?;
        Some(if self.answered { WAKE } else { WAKE_FIRST })
    }

    fn text(&self) -> Option<String> {
        self.ready.as_ref().map(|version| format!(" ↑ {version} "))
    }

    /// The cells the label takes from the model label, the piece of border between them included. 0 = no label
    pub fn width(&self) -> u16 {
        self.text().map_or(0, |text| text.width() as u16 + 1)
    }

    /// Draw the label at the left of `border`, what the model label left free. Not drawn if it doesn't fit
    pub fn render(&mut self, border: Rect, buf: &mut Buffer) {
        self.area = Rect::default();
        let Some(text) = self.text().filter(|_| self.width() <= border.width) else {
            return;
        };
        self.area = Rect::new(border.x + 1, border.y, self.width() - 1, 1);
        let style = if self.hovered {
            Style::new().fg(ACCENT).bold()
        } else {
            Style::new().fg(UPDATE_LABEL)
        };
        Span::styled(text, style).render(self.area, buf);
    }

    /// The input box isn't on screen: an invisible label can't be hovered or clicked
    pub fn hide(&mut self) {
        self.area = Rect::default();
        self.hovered = false;
        self.pressed = false;
    }

    pub fn contains(&self, pos: Position) -> bool {
        self.area.contains(pos)
    }

    /// Handle a mouse event. Returns true when the label was clicked
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        let over = self.contains(Position::new(mouse.column, mouse.row));
        match mouse.kind {
            MouseEventKind::Moved => {
                self.hovered = over;
                false
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.pressed = over;
                false
            }
            MouseEventKind::Up(MouseButton::Left) => std::mem::take(&mut self.pressed) && over,
            _ => false,
        }
    }
}
