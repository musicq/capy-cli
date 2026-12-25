//! The sandbox in the TUI: `/allow`, `/sandbox` with its page, and ` no sandbox ` on the input box's border. The session
//! has the sandbox (session/access.rs)

use super::App;
use super::palette::{Page, SandboxPage};
use super::toast::ToastKind;
use crate::sandbox::{Info, Opening, State, Until};
use crate::session::{Command, ErrorCode, Response};

const OLD_PROCESS: &str = "This thread's background process is an older capy without a sandbox. It changes to this \
                           version when nothing runs in it";
const OFF: &str = "Sandbox off in this thread: commands can reach all your files";
const ON: &str = "Sandbox on: commands stay inside this project";
/// On the border, for as long as it is so
pub const NONE: &str = " no sandbox ";

/// What `/allow` was given: `~/code/shared write project`
#[derive(Debug, PartialEq)]
struct Allow<'a> {
    what: &'a str,
    write: bool,
    until: Until,
}

/// The words after the path, in any order. A path may have blanks: only the last words count
fn parse(args: &str) -> Allow<'_> {
    let mut allow = Allow {
        what: args.trim(),
        write: false,
        until: Until::Thread,
    };
    while let Some((rest, word)) = allow.what.rsplit_once(char::is_whitespace) {
        match word {
            "write" => allow.write = true,
            "read" => {}
            "project" => allow.until = Until::Project,
            "always" => allow.until = Until::Always,
            _ => break,
        }
        allow.what = rest.trim_end();
    }
    allow
}

/// `Open in this thread: ~/Documents (read)`
fn opened(opening: &Opening) -> String {
    let until = opening.until.words();
    let what = &opening.what;
    let is_path = what.starts_with(['/', '~']);
    let how = match (is_path, opening.write) {
        (false, _) => "",
        (true, false) => " (read)",
        (true, true) => " (write)",
    };
    format!("Open {until}: {what}{how} · /sandbox")
}

impl App {
    /// Nothing holds commands back: switched off, not possible here, or an older process
    pub(super) fn has_no_sandbox(&self) -> bool {
        match &self.sandbox {
            _ if !self.can("sandbox") => true,
            Some(info) => info.state != State::On,
            None => false,
        }
    }

    pub(super) fn sandbox_changed(&mut self, info: Info) {
        if let Some(open) = &mut self.page
            && let Page::Sandbox(page) = &mut open.page
        {
            page.update(info.clone());
        }
        self.sandbox = Some(info);
    }

    /// `/allow` with something to open
    pub(super) fn allow(&mut self, args: &str) -> Result<(), String> {
        self.has_sandbox_process()?;
        let Allow { what, write, until } = parse(args);
        // Typed a second time, it is meant
        let sure = self.unsure.take().is_some_and(|asked| asked == args.trim());
        let command = Command::AccessAllow {
            what: what.to_string(),
            write,
            until,
            sure,
        };
        match self.request(command) {
            Ok(Response::Sandbox {
                sandbox, opened: o, ..
            }) => {
                self.sandbox_changed(sandbox);
                if let Some(opening) = o {
                    self.toast.show(ToastKind::Success, opened(&opening));
                }
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) => {
                if e.code == ErrorCode::Unsure {
                    self.unsure = Some(args.trim().to_string());
                }
                Err(e.message)
            }
        }
    }

    fn has_sandbox_process(&self) -> Result<(), String> {
        match self.can("sandbox") {
            true => Ok(()),
            false => Err(OLD_PROCESS.to_string()),
        }
    }

    pub(super) fn open_sandbox(&mut self) -> Result<(), String> {
        self.has_sandbox_process()?;
        match self.request(Command::SandboxGet) {
            Ok(Response::Sandbox { sandbox, mcp, .. }) => {
                self.sandbox = Some(sandbox.clone());
                let page = SandboxPage::new(sandbox, mcp, super::home_dir().as_deref());
                self.open_page(Page::Sandbox(page));
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) => Err(e.message),
        }
    }

    pub(super) fn set_sandbox(&mut self, on: bool) -> Result<(), String> {
        self.has_sandbox_process()?;
        match self.request(Command::SandboxSet { on }) {
            Ok(Response::Sandbox { sandbox, .. }) => {
                self.sandbox_changed(sandbox);
                self.toast
                    .show(ToastKind::Success, if on { ON } else { OFF });
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) => Err(e.message),
        }
    }

    pub(super) fn close_access(&mut self, opening: Opening) -> Result<(), String> {
        let Opening { what, until, .. } = opening;
        match self.request(Command::AccessClose { what, until }) {
            Ok(Response::Sandbox { sandbox, .. }) => {
                self.sandbox_changed(sandbox);
                let text = "Closed. A command that runs already keeps what it had";
                self.toast.show(ToastKind::Success, text);
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) => Err(e.message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_takes_its_words_from_the_end() {
        let allow = |what, write, until| Allow { what, write, until };
        for (args, expected) in [
            ("~/Documents", allow("~/Documents", false, Until::Thread)),
            ("~/a b/c  write", allow("~/a b/c", true, Until::Thread)),
            ("~/x write project", allow("~/x", true, Until::Project)),
            ("$KEY always", allow("$KEY", false, Until::Always)),
            ("ssh project", allow("ssh", false, Until::Project)),
            // The last word is all there is
            ("project", allow("project", false, Until::Thread)),
            (
                "~/my write notes",
                allow("~/my write notes", false, Until::Thread),
            ),
        ] {
            assert_eq!(parse(args), expected, "{args}");
        }
    }
}
