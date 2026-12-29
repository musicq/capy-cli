//! What capy says outside its own screen, for people who look at something else: in the title of the window or tab, and
//! in a notification or with the bell (docs/design/production.md, section 8).
//!
//! The App works out what the thread does ([`Now`]) and passes it in each round of its loop. Everything here follows the
//! changes of that, so nothing is written per frame.

use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use super::header;
use crate::llm::{Notify, TuiConfig};

/// Longest name of a project
const PROJECT: usize = 60;
/// Longest text of a question
const QUESTION: usize = 100;
/// Work that took less is no news when it is over: whoever started it is still there
const LONG: Duration = Duration::from_secs(10);
/// After a turn the next one may start by itself: for a message that waited, or a task that ended (a quarter of a second
/// later). Then the work isn't over
const SETTLE: Duration = Duration::from_secs(1);

/// What the thread does
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Now {
    Idle,
    /// A turn runs, or a compaction
    Working,
    /// The turn waits for the answer to this approval
    Asking(u64),
}

/// How a turn ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    Done,
    Failed,
    /// By the user, who knows
    Cancelled,
}

/// How a notification gets to the user
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// OSC 9: the terminal shows the text as a notification of the system
    Text,
    /// The terminal marks the tab, makes a sound, or whatever it is set to do
    Bell,
}

impl Channel {
    /// Only terminals that are known to show OSC 9: another one says nothing at all then. `var`: the environment
    pub fn of(var: impl Fn(&str) -> Option<String>) -> Self {
        let has = |name| var(name).is_some_and(|value| !value.is_empty());
        // They may not pass OSC 9 on, and inherit the variables of the terminal they were started in
        if ["TMUX", "STY", "ZELLIJ"].into_iter().any(has) {
            return Channel::Bell;
        }
        let term = var("TERM").unwrap_or_default();
        let known = match var("TERM_PROGRAM") {
            _ if matches!(term.as_str(), "xterm-kitty" | "xterm-ghostty") => true,
            // The next ones may be another terminal's, in which this one was started
            Some(name) if !name.is_empty() => {
                matches!(name.as_str(), "iTerm.app" | "ghostty" | "WezTerm")
            }
            _ => has("KITTY_WINDOW_ID") || has("WEZTERM_PANE"),
        };
        match known {
            true => Channel::Text,
            false => Channel::Bell,
        }
    }
}

pub struct Attention {
    settings: TuiConfig,
    channel: Channel,
    /// The terminal says when its window or tab comes to the front and when it leaves it. One that doesn't counts as in
    /// front
    in_front: bool,
    /// When the work began that goes on now or was just over
    since: Option<Instant>,
    /// The last turn ended, and it isn't clear yet whether another one follows
    over: Option<(Instant, How)>,
    /// The question that the user knows of
    asked: Option<u64>,
    /// The name of the project's folder
    project: String,
    /// The title that the window has now
    title: String,
}

impl Attention {
    pub fn new(settings: TuiConfig, channel: Channel) -> Self {
        Self {
            settings,
            channel,
            in_front: true,
            since: None,
            over: None,
            asked: None,
            project: String::new(),
            title: String::new(),
        }
    }

    /// Another thread is open. What it does already, and what happened in it before, is no news
    pub fn attached(&mut self, project: String, now: Now, at: Instant) {
        self.project = project;
        self.since = (now != Now::Idle).then_some(at);
        self.over = None;
        self.asked = match now {
            Now::Asking(id) => Some(id),
            Now::Idle | Now::Working => None,
        };
    }

    /// The terminal was taken, for the first time or again. The title is its own until capy sets one, and whoever started
    /// capy looks at it
    pub fn taken(&mut self) {
        self.title.clear();
        self.in_front = true;
    }

    /// The window or tab came to the front, or left it
    pub fn front(&mut self, in_front: bool) {
        self.in_front = in_front;
    }

    /// A turn ended while this window was there
    pub fn ended(&mut self, how: How, at: Instant) {
        self.over = Some((at, how));
    }

    /// When [`Self::follow`] has to be called again although nothing happens
    pub fn next(&self, at: Instant) -> Option<Duration> {
        let (ended, _) = self.over?;
        Some((ended + SETTLE).saturating_duration_since(at))
    }

    /// What to write to the terminal now that the thread does this. `question`: what is asked, for [`Now::Asking`]
    pub fn follow(&mut self, now: Now, question: impl FnOnce() -> String, at: Instant) -> String {
        let mut out = self.set_title(now);
        if let Some(news) = self.news(now, question, at)
            && self.wants_news()
        {
            out += &match self.channel {
                Channel::Text => format!("\x1b]9;{news}\x1b\\"),
                Channel::Bell => "\x07".to_string(),
            };
        }
        out
    }

    fn wants_news(&self) -> bool {
        match self.settings.notify {
            Notify::Unfocused => !self.in_front,
            Notify::Always => true,
            Notify::Off => false,
        }
    }

    /// What has happened that somebody who doesn't look should know
    fn news(&mut self, now: Now, question: impl FnOnce() -> String, at: Instant) -> Option<String> {
        if now == Now::Idle {
            let Some((ended, how)) = self.over else {
                // It went away without an end, like another thread's
                self.since = None;
                return None;
            };
            if at.saturating_duration_since(ended) < SETTLE {
                return None;
            }
            self.over = None;
            let since = self.since.take()?;
            let word = match how {
                How::Done => "done",
                How::Failed => "failed",
                How::Cancelled => return None,
            };
            let long = ended.saturating_duration_since(since) >= LONG;
            return long.then(|| self.text(&format!(": {word}")));
        }
        // Another turn followed. After one that was cancelled it is new work
        if let Some((_, How::Cancelled)) = self.over.take() {
            self.since = None;
        }
        self.since.get_or_insert(at);
        let Now::Asking(id) = now else {
            return None;
        };
        if self.asked.replace(id) == Some(id) {
            return None;
        }
        let question = plain(&question(), QUESTION);
        Some(self.text(&format!(" needs you: {question}")))
    }

    /// The project and what is with it
    fn text(&self, what: &str) -> String {
        // `9;4;…` is a progress bar in several terminals, and other numbers mean something in others
        let number = self.project.starts_with(|c: char| c.is_ascii_digit());
        let before = if number { "capy · " } else { "" };
        format!("{before}{}{what}", self.project)
    }

    fn set_title(&mut self, now: Now) -> String {
        let mut out = String::new();
        if self.settings.title {
            // First what matters: a tab cuts off the end
            let state = match now {
                Now::Idle => "capy",
                Now::Working => "working",
                Now::Asking(_) => "needs you",
            };
            let title = format!("{state} · {}", self.project);
            if title != self.title {
                // Writing to a String can't fail
                let _ = write!(out, "{}", set_title(&title));
                self.title = title;
            }
        }
        out
    }
}

/// The escape sequence for this title: OSC 2, the window's and tab's, without the icon's
pub fn set_title(title: &str) -> String {
    format!("\x1b]2;{title}\x1b\\")
}

/// A project's name: its folder's, and `~` for the home folder
pub fn project_name(dir: &Path, home: Option<&Path>) -> String {
    let shown = header::shown_dir(dir, home);
    let name = shown.rsplit('/').find(|part| !part.is_empty());
    plain(name.unwrap_or("/"), PROJECT)
}

/// `text` as it can go into an escape sequence: on one line, without control characters, which could end the sequence and
/// start another one, and without those that turn the direction of writing around, which can make a text look like
/// another. At most `most` characters
pub fn plain(text: &str, most: usize) -> String {
    let turns = |c: char| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let words = text.split_whitespace().map(|word| {
        let kept = word.chars().filter(|&c| !c.is_control() && !turns(c));
        kept.collect::<String>()
    });
    let words: Vec<String> = words.filter(|word| !word.is_empty()).collect();
    let text = words.join(" ");
    if text.chars().count() <= most {
        return text;
    }
    let cut: String = text.chars().take(most - 1).collect();
    format!("{cut}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attention(settings: TuiConfig) -> Attention {
        let mut attention = Attention::new(settings, Channel::Text);
        attention.attached("api-server".into(), Now::Idle, Instant::now());
        attention
    }

    /// An [`Attention`] without a title, and a clock that only the test moves
    struct Clock {
        attention: Attention,
        now: Instant,
    }

    impl Clock {
        fn new(notify: Notify) -> Self {
            let settings = TuiConfig {
                notify,
                title: false,
            };
            Self {
                attention: attention(settings),
                now: Instant::now(),
            }
        }

        /// Somebody who has gone to another window
        fn away() -> Self {
            let mut clock = Self::new(Notify::Unfocused);
            clock.attention.front(false);
            clock
        }

        /// So many seconds later the thread does this
        fn after(&mut self, seconds: u64, now: Now) -> String {
            self.now += Duration::from_secs(seconds);
            let question = || "git push origin main".to_string();
            self.attention.follow(now, question, self.now)
        }

        fn ended(&mut self, how: How) {
            self.attention.ended(how, self.now);
        }

        /// A turn of this length, and what is said a while after it
        fn turn(&mut self, seconds: u64, how: How) -> String {
            assert_eq!(self.after(0, Now::Working), "");
            assert_eq!(self.after(seconds, Now::Working), "");
            self.ended(how);
            assert_eq!(self.after(0, Now::Idle), "");
            self.after(1, Now::Idle)
        }
    }

    fn osc9(text: &str) -> String {
        format!("\x1b]9;{text}\x1b\\")
    }

    #[test]
    fn a_long_turn_that_is_over_is_told_once() {
        let mut clock = Clock::away();
        assert_eq!(clock.turn(10, How::Done), osc9("api-server: done"));
        assert_eq!(clock.after(5, Now::Idle), "");
        assert_eq!(clock.turn(60, How::Failed), osc9("api-server: failed"));
        assert_eq!(clock.turn(9, How::Done), "");
        assert_eq!(clock.turn(60, How::Cancelled), "");
        assert_eq!(clock.attention.next(clock.now), None);
    }

    #[test]
    fn a_question_is_told_once_and_at_once() {
        let mut clock = Clock::away();
        let asks = osc9("api-server needs you: git push origin main");
        assert_eq!(clock.after(0, Now::Working), "");
        assert_eq!(clock.after(1, Now::Asking(1)), asks);
        assert_eq!(clock.after(1, Now::Asking(1)), "");
        // The next one right behind the answer
        assert_eq!(clock.after(1, Now::Asking(2)), asks);
        assert_eq!(clock.after(1, Now::Working), "");
    }

    #[test]
    fn who_looks_at_the_window_is_not_called() {
        let mut clock = Clock::new(Notify::Unfocused);
        assert_eq!(clock.turn(60, How::Done), "");
        assert_eq!(clock.after(0, Now::Asking(1)), "");
        // Leaving with the question open: the title says it
        clock.attention.front(false);
        assert_eq!(clock.after(5, Now::Asking(1)), "");
        // Back again
        clock.attention.front(true);
        assert_eq!(clock.after(1, Now::Asking(2)), "");

        let mut clock = Clock::new(Notify::Always);
        assert_eq!(clock.turn(60, How::Done), osc9("api-server: done"));
        let mut clock = Clock::new(Notify::Off);
        clock.attention.front(false);
        assert_eq!(clock.turn(60, How::Done), "");
        assert_eq!(clock.after(0, Now::Asking(1)), "");
    }

    #[test]
    fn nothing_is_told_between_turns_that_follow_each_other() {
        let mut clock = Clock::away();
        clock.after(0, Now::Working);
        clock.now += Duration::from_secs(8);
        clock.ended(How::Done);
        // The task's report comes a moment later
        assert_eq!(clock.after(0, Now::Idle), "");
        let wait = clock.attention.next(clock.now);
        assert_eq!(wait, Some(SETTLE));
        clock.now += Duration::from_millis(300);
        assert_eq!(clock.after(0, Now::Working), "");
        assert_eq!(clock.attention.next(clock.now), None);
        // A message that waited starts its turn in the same moment
        clock.now += Duration::from_secs(1);
        clock.ended(How::Done);
        assert_eq!(clock.after(0, Now::Working), "");
        // Together they were long
        clock.now += Duration::from_secs(1);
        clock.ended(How::Done);
        assert_eq!(clock.after(1, Now::Idle), osc9("api-server: done"));

        // But not together with what the user cancelled
        clock.after(0, Now::Working);
        clock.now += Duration::from_secs(60);
        clock.ended(How::Cancelled);
        clock.after(0, Now::Working);
        clock.now += Duration::from_secs(1);
        clock.ended(How::Done);
        assert_eq!(clock.after(1, Now::Idle), "");
    }

    #[test]
    fn what_was_there_when_the_window_opened_is_no_news() {
        let mut clock = Clock::away();
        // The replay has the ends of old turns
        clock.ended(How::Done);
        let now = clock.now;
        clock
            .attention
            .attached("api-server".into(), Now::Asking(3), now);
        assert_eq!(clock.after(0, Now::Asking(3)), "");
        // From here on it is
        assert_eq!(clock.after(5, Now::Working), "");
        assert!(clock.after(1, Now::Asking(4)).contains("needs you"));
        clock.now += Duration::from_secs(4);
        clock.ended(How::Done);
        assert_eq!(clock.after(1, Now::Idle), osc9("api-server: done"));
    }

    #[test]
    fn a_text_never_starts_with_a_number() {
        let mut clock = Clock::away();
        let now = clock.now;
        clock.attention.attached("4;1;50".into(), Now::Idle, now);
        assert_eq!(clock.turn(60, How::Done), osc9("capy · 4;1;50: done"));
    }

    #[test]
    fn only_terminals_that_show_the_text_get_it() {
        let channel = |vars: &[(&str, &str)]| {
            Channel::of(|name| {
                let var = vars.iter().find(|(known, _)| *known == name);
                var.map(|(_, value)| value.to_string())
            })
        };
        for vars in [
            &[("TERM_PROGRAM", "iTerm.app")][..],
            &[("TERM_PROGRAM", "ghostty")],
            &[("TERM_PROGRAM", "WezTerm")],
            &[("TERM", "xterm-kitty")],
            // Over ssh there is only this one
            &[("TERM", "xterm-ghostty")],
            &[("TERM", "xterm-256color"), ("KITTY_WINDOW_ID", "1")],
            &[("WEZTERM_PANE", "0")],
        ] {
            assert_eq!(channel(vars), Channel::Text, "{vars:?}");
            let inside = [vars, &[("TMUX", "/tmp/tmux-501/default,1,0")]].concat();
            assert_eq!(channel(&inside), Channel::Bell, "{inside:?}");
        }
        for vars in [
            &[][..],
            &[("TERM_PROGRAM", "Apple_Terminal")],
            &[("TERM", "screen-256color"), ("STY", "1.x")],
            // An editor that was started in kitty
            &[("TERM_PROGRAM", "vscode"), ("KITTY_WINDOW_ID", "1")],
        ] {
            assert_eq!(channel(vars), Channel::Bell, "{vars:?}");
        }
        let mut clock = Clock::away();
        clock.attention.channel = Channel::Bell;
        assert_eq!(clock.turn(60, How::Done), "\x07");
    }

    #[test]
    fn the_title_is_written_when_it_changes() {
        let mut attention = attention(TuiConfig::default());
        let follow =
            |attention: &mut Attention, now| attention.follow(now, String::new, Instant::now());
        for (now, title) in [
            (Now::Idle, Some("capy · api-server")),
            (Now::Idle, None),
            (Now::Working, Some("working · api-server")),
            (Now::Working, None),
            (Now::Asking(1), Some("needs you · api-server")),
            // The next question
            (Now::Asking(2), None),
            (Now::Idle, Some("capy · api-server")),
        ] {
            let expected = title.map(set_title).unwrap_or_default();
            assert_eq!(follow(&mut attention, now), expected, "{now:?}");
        }
        // Suspended and continued: the shell has had its own meanwhile
        attention.taken();
        let title = set_title("capy · api-server");
        assert_eq!(follow(&mut attention, Now::Idle), title);
        attention.attached("other".into(), Now::Idle, Instant::now());
        let title = set_title("capy · other");
        assert_eq!(follow(&mut attention, Now::Idle), title);
    }

    #[test]
    fn a_project_is_called_like_its_folder() {
        let name = |dir: &str| project_name(Path::new(dir), Some(Path::new("/home/me")));
        assert_eq!(name("/home/me/code/api-server"), "api-server");
        assert_eq!(name("/srv/www"), "www");
        assert_eq!(name("/home/me"), "~");
        assert_eq!(name("/"), "/");
    }

    #[test]
    fn nothing_gets_out_of_an_escape_sequence() {
        assert_eq!(plain("a\x1b\\\x1b]2;b\x07c\u{9c}d", 99), "a\\]2;bcd");
        assert_eq!(
            plain(" git  push\n\torigin \x07 main", 99),
            "git push origin main"
        );
        assert_eq!(plain("evil\u{202e}txt.sh", 99), "eviltxt.sh");
        assert_eq!(plain("修复失败的测试", 7), "修复失败的测试");
        assert_eq!(plain("修复失败的测试", 6), "修复失败的…");
    }
}
