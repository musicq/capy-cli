//! What a call changed that git runs later, outside the sandbox: the repository's hooks, and settings that name
//! programs. Closing them would break husky, `git config` and `git clone`, so the user is told instead.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::Plan;

/// More hooks than git knows; a folder with thousands of files isn't looked through
const MOST: usize = 200;

/// The repository's hooks and settings before a call
#[derive(Debug, Default)]
pub struct Watch {
    seen: Option<(PathBuf, State)>,
}

#[derive(Debug, Default, PartialEq)]
struct State {
    /// By name. When the inode last changed can't be set back by a program
    hooks: BTreeMap<String, Stamp>,
    /// Settings that name programs, as `core.hookspath=…`
    settings: BTreeSet<String>,
}

type Stamp = (u64, u64, i64, i64);

impl Watch {
    pub fn new(plan: &Plan) -> Self {
        let dir = plan.is_on().then(|| git_dir(&plan.project)).flatten();
        Self {
            seen: dir.map(|dir| {
                let state = state(&dir);
                (dir, state)
            }),
        }
    }

    /// What is new since then, and when it runs
    pub fn changed(&self) -> Vec<(String, &'static str)> {
        let Some((dir, before)) = &self.seen else {
            return Vec::new();
        };
        let now = state(dir);
        let hooks = now.hooks.iter();
        let hooks = hooks.filter(|(name, stamp)| before.hooks.get(*name) != Some(stamp));
        let hooks = hooks.map(|(name, _)| (format!(".git/hooks/{name}"), when(name)));
        let settings = now.settings.difference(&before.settings);
        let settings: BTreeSet<&str> = settings
            .filter_map(|line| Some(line.split_once('=')?.0))
            .collect();
        let settings = settings
            .into_iter()
            .map(|key| (format!("{key} in .git/config"), GIT));
        hooks.chain(settings).collect()
    }
}

const GIT: &str = "use git here";

/// "when you …"
fn when(hook: &str) -> &'static str {
    match hook {
        "pre-commit" | "prepare-commit-msg" | "commit-msg" | "post-commit" => "commit",
        "pre-push" => "push",
        _ => GIT,
    }
}

/// The repository's own folder, which is another one than the project's in a worktree
fn git_dir(project: &[PathBuf]) -> Option<PathBuf> {
    match project {
        [_, git, ..] => Some(git.clone()),
        [root] => Some(root.join(".git")),
        [] => None,
    }
}

fn state(dir: &Path) -> State {
    let mut state = State::default();
    let hooks = fs::read_dir(dir.join("hooks"));
    for entry in hooks.into_iter().flatten().flatten().take(MOST) {
        let name = entry.file_name().to_string_lossy().into_owned();
        // git's own examples, which don't run. `git init` makes them
        if name.ends_with(".sample") {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            state.hooks.insert(name, stamp(&meta));
        }
    }
    for name in ["config", "config.worktree"] {
        let text = fs::read(dir.join(name)).unwrap_or_default();
        state
            .settings
            .extend(programs(&String::from_utf8_lossy(&text)));
    }
    state
}

#[cfg(unix)]
fn stamp(meta: &fs::Metadata) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    (meta.ino(), meta.size(), meta.ctime(), meta.ctime_nsec())
}

#[cfg(not(unix))]
fn stamp(meta: &fs::Metadata) -> Stamp {
    (0, meta.len(), 0, 0)
}

/// The settings in a git config that make git run something
fn programs(config: &str) -> impl Iterator<Item = String> {
    let mut section = String::new();
    config.lines().filter_map(move |line| {
        let mut line = line.trim();
        if let Some(rest) = line.strip_prefix('[') {
            let (name, rest) = rest.split_once(']')?;
            section = name.split_whitespace().next()?.to_lowercase();
            // A setting may follow on the same line
            line = rest.trim();
        }
        let (key, value) = line.split_once('=')?;
        let key = format!("{section}.{}", key.trim().to_lowercase());
        let value = value.trim();
        runs(&key, value).then(|| format!("{key}={value}"))
    })
}

fn runs(key: &str, value: &str) -> bool {
    let last = key.rsplit('.').next().unwrap_or(key);
    match key.split('.').next().unwrap_or("") {
        "alias" => value.trim_start_matches('"').starts_with('!'),
        "core" => match last {
            "fsmonitor" => !matches!(value, "true" | "false"),
            _ => matches!(
                last,
                "hookspath" | "editor" | "pager" | "sshcommand" | "askpass" | "gitproxy"
            ),
        },
        "include" | "includeif" => last == "path",
        "filter" => matches!(last, "clean" | "smudge" | "process"),
        "diff" => matches!(last, "command" | "textconv" | "external"),
        "merge" => last == "driver",
        "difftool" | "mergetool" => last == "cmd",
        "credential" => last == "helper",
        "gpg" => last == "program",
        "pager" => !matches!(value, "true" | "false"),
        "sequence" => last == "editor",
        "remote" => matches!(last, "uploadpack" | "receivepack" | "vcs"),
        "submodule" => last == "update" && value.starts_with('!'),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch(dir: &Path) -> Watch {
        Watch {
            seen: Some((dir.to_path_buf(), state(dir))),
        }
    }

    #[test]
    fn new_and_changed_hooks_are_named_and_examples_arent() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = dir.path().join("hooks");
        fs::create_dir(&hooks).unwrap();
        fs::write(hooks.join("pre-push"), "a").unwrap();
        fs::write(hooks.join("post-merge"), "a").unwrap();
        let before = watch(dir.path());
        assert!(before.changed().is_empty());
        fs::write(hooks.join("pre-commit"), "x").unwrap();
        fs::write(hooks.join("pre-rebase.sample"), "x").unwrap();
        fs::write(hooks.join("pre-push"), "ab").unwrap();
        fs::remove_file(hooks.join("post-merge")).unwrap();
        assert_eq!(
            before.changed(),
            [
                (".git/hooks/pre-commit".to_string(), "commit"),
                (".git/hooks/pre-push".to_string(), "push"),
            ]
        );
        assert!(watch(dir.path()).changed().is_empty());
        // Nothing there is nothing changed
        assert!(watch(&dir.path().join("none")).changed().is_empty());
    }

    #[test]
    fn settings_that_run_programs_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        fs::write(
            &config,
            "[core]\n\tbare = false\n\teditor = vi\n[alias]\n\tst = status\n",
        )
        .unwrap();
        let before = watch(dir.path());
        fs::write(
            &config,
            "[core]\n\tbare = false\n\tEditor = vi\n\thooksPath = .husky\n\tfsmonitor = true\n\
             [user] name = T\n[alias]\n\tst = status -s\n\tx = !sh x\n[filter \"a.b\"]\n\tclean = ./c\n\
             [remote \"origin\"]\n\turl = x\n",
        )
        .unwrap();
        let names: Vec<_> = before.changed().into_iter().map(|(name, _)| name).collect();
        assert_eq!(
            names,
            [
                "alias.x in .git/config",
                "core.hookspath in .git/config",
                "filter.clean in .git/config"
            ]
        );
    }
}
