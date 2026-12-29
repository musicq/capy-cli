//! What capy says outside its own screen: in the title of the window or tab, for people who look at something else
//! (docs/design/production.md, section 8).
//!
//! The App works out what the thread does ([`Now`]) and passes it in each round of its loop. Everything here follows the
//! changes of that, so nothing is written per frame.

use std::fmt::Write as _;
use std::path::Path;

use super::header;
use crate::llm::TuiConfig;

/// Longest name of a project
const PROJECT: usize = 60;

/// What the thread does
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Now {
    Idle,
    /// A turn runs, or a compaction
    Working,
    /// The turn waits for the answer to this approval
    Asking(u64),
}

pub struct Attention {
    settings: TuiConfig,
    /// The name of the project's folder
    project: String,
    /// The title that the window has now
    title: String,
}

impl Attention {
    pub fn new(settings: TuiConfig) -> Self {
        Self {
            settings,
            project: String::new(),
            title: String::new(),
        }
    }

    /// Another thread is open
    pub fn attached(&mut self, project: String) {
        self.project = project;
    }

    /// The terminal was taken, for the first time or again. The title is its own until capy sets one
    pub fn taken(&mut self) {
        self.title.clear();
    }

    /// What to write to the terminal now that the thread does this
    pub fn follow(&mut self, now: Now) -> String {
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
        let mut attention = Attention::new(settings);
        attention.attached("api-server".into());
        attention
    }

    #[test]
    fn the_title_is_written_when_it_changes() {
        let mut attention = attention(TuiConfig::default());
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
            assert_eq!(attention.follow(now), expected, "{now:?}");
        }
        // Suspended and continued: the shell has had its own meanwhile
        attention.taken();
        assert_eq!(attention.follow(Now::Idle), set_title("capy · api-server"));
        attention.attached("other".into());
        assert_eq!(attention.follow(Now::Idle), set_title("capy · other"));
    }

    #[test]
    fn no_title_when_the_config_says_so() {
        let settings = TuiConfig { title: false };
        assert_eq!(attention(settings).follow(Now::Working), "");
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
