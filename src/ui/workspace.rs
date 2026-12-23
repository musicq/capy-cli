//! Where the thread works, on the right of the input box's bottom border: `~/code/capy (main)`.
//!
//! The branch is read from the repository's HEAD file, again every few seconds: it changes under capy's feet when
//! the user switches branches in another terminal. Outside a git repository only the directory is shown

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr;

use super::header;
use super::theme::MODEL_LABEL;

/// How long a branch read from HEAD is trusted
const REREAD: Duration = Duration::from_secs(3);
/// Fewest cells of the directory kept when it's cut from the left (the "…" included); with less room it hides
const MIN_DIR: usize = 8;

pub struct WorkspaceLabel {
    root: PathBuf,
    /// The directory as shown, with the home directory as ~
    dir: String,
    /// Whether to look for a branch at all (tests don't: they would see the checkout's branch)
    git: bool,
    /// The branch, or the short commit of a detached HEAD, and when it was read
    branch: Option<String>,
    read: Option<Instant>,
}

impl WorkspaceLabel {
    pub fn new(root: PathBuf, dir: String, git: bool) -> Self {
        WorkspaceLabel {
            root,
            dir,
            git,
            branch: None,
            read: None,
        }
    }

    /// Draw on the input box's bottom border row, right-aligned. Nothing when not even a cut directory fits
    pub fn render(&mut self, border: Rect, buf: &mut Buffer) {
        self.refresh();
        let Some(line) = line(&self.dir, self.branch.as_deref(), border.width) else {
            return;
        };
        let width = line.width() as u16;
        line.render(Rect::new(border.right() - width, border.y, width, 1), buf);
    }

    fn refresh(&mut self) {
        if !self.git || self.read.is_some_and(|read| read.elapsed() < REREAD) {
            return;
        }
        self.branch = branch(&self.root);
        self.read = Some(Instant::now());
    }
}

/// ` dir (branch) `, the directory cut from the left when it's long; without the branch when even that doesn't fit
fn line(dir: &str, branch: Option<&str>, room: u16) -> Option<Line<'static>> {
    let style = Style::new().fg(MODEL_LABEL);
    let branch = branch.map(|branch| format!(" ({branch})"));
    for branch in [branch.as_deref(), None] {
        // The blanks on each side
        let fixed = 2 + branch.map_or(0, str::width);
        let Some(left) = usize::from(room).checked_sub(fixed) else {
            continue;
        };
        if left < MIN_DIR.min(dir.width()) {
            continue;
        }
        let dir = header::fit(dir, left as i32);
        let mut spans = vec![Span::styled(format!(" {dir}"), style)];
        if let Some(branch) = branch {
            spans.push(Span::styled(
                branch.to_string(),
                style.add_modifier(Modifier::DIM),
            ));
        }
        spans.push(Span::styled(" ", style));
        return Some(Line::from(spans));
    }
    None
}

/// The branch checked out in the repository dir is in: from HEAD, with no git process. A detached HEAD gives its
/// short commit. None outside a repository
fn branch(dir: &Path) -> Option<String> {
    let dot_git = dir
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|git| git.exists())?;
    // A worktree or submodule has a file that says where its git directory is
    let git_dir = if dot_git.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let path = Path::new(text.trim().strip_prefix("gitdir:")?.trim());
        dot_git.parent()?.join(path)
    } else {
        dot_git
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    match head.strip_prefix("ref:") {
        Some(name) => {
            let name = name.trim();
            Some(name.strip_prefix("refs/heads/").unwrap_or(name).to_string())
        }
        None => head.get(..7).map(str::to_string),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(dir: &str, branch: Option<&str>, room: u16) -> Option<String> {
        line(dir, branch, room).map(|line| line.to_string())
    }

    #[test]
    fn cuts_the_directory_then_drops_the_branch() {
        let dir = "~/github/musicq/wren";
        assert_eq!(
            text(dir, Some("main"), 80).as_deref(),
            Some(" ~/github/musicq/wren (main) ")
        );
        assert_eq!(
            text(dir, None, 80).as_deref(),
            Some(" ~/github/musicq/wren ")
        );
        assert_eq!(
            text(dir, Some("main"), 20).as_deref(),
            Some(" …usicq/wren (main) ")
        );
        // 8 cells of the directory are the least next to the branch
        assert_eq!(
            text(dir, Some("main"), 17).as_deref(),
            Some(" …cq/wren (main) ")
        );
        assert_eq!(
            text(dir, Some("main"), 16).as_deref(),
            Some(" …b/musicq/wren ")
        );
        assert_eq!(text(dir, Some("main"), 9), None);
        // A short directory needs no more than itself
        assert_eq!(text("~", Some("main"), 10).as_deref(), Some(" ~ (main) "));
    }

    #[test]
    fn reads_the_branch_from_head() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let nested = repo.join("src/deep");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(branch(&nested), None);

        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        assert_eq!(branch(&nested).as_deref(), Some("feature/x"));
        std::fs::write(repo.join(".git/HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(branch(&repo).as_deref(), Some("0123456"));

        // A worktree: .git is a file pointing elsewhere, relative paths from where it is
        let worktree = root.path().join("worktree");
        let git_dir = repo.join(".git/worktrees/wt");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/wt\n").unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
        assert_eq!(branch(&worktree).as_deref(), Some("wt"));
    }
}
