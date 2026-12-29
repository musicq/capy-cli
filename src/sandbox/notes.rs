//! What capy adds to a result when something was closed: `[capy: … is closed: …]`. Or when a command failed and its exit
//! code doesn't say so.
//!
//! The model reads it, the row of the call is made from it, and `capy -p` reports it. The system doesn't say what it
//! refused, so [`about`] looks for paths next to its errors and asks the rules about each. A command can print anything,
//! so nothing opens because of a note, and lines of its own that look like one are changed ([`unforged`]).

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};

use super::hooks::Watch;
use super::rules::Why;
use super::{Ask, Closed, Group, Plan};

const START: &str = "[capy: ";
/// At most so many closed things are named
const NAMED: usize = 3;
const CHANGED: &str = " was changed. It runs outside the sandbox when the user next does this: ";
const NOT_RUN: &str = " can't work in the sandbox";
const IN_PIPE: &str = " in this pipe ended with ";

/// A note in a result, for the screen and for `capy -p`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    Closed {
        what: String,
        write: bool,
        /// None: the user can open it
        never: Option<String>,
        /// More closed things
        others: Vec<String>,
    },
    Hidden(String),
    /// `sudo`
    NotRun(String),
    /// What a command changed that runs outside, and when: "when you …"
    Changed(String, String),
    /// A part of a pipe that failed although the command didn't, and its exit code
    InPipe(String, String),
}

impl fmt::Display for Closed {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&closed_line(std::slice::from_ref(self)))
    }
}

impl std::error::Error for Closed {}

fn closed_line(closed: &[Closed]) -> String {
    let Some(first) = closed.first() else {
        return String::new();
    };
    let shown = &first.shown;
    let why = match first.why {
        Why::Outside => "outside this project",
        Why::Keys(_) => "a key, which can't be opened",
        Why::Capy => "capy's own folder, which can't be opened",
    };
    let writing = if first.write { " for writing" } else { "" };
    let more: String = match &closed[1..] {
        [] => String::new(),
        more => {
            let names: Vec<&str> = more.iter().map(|closed| closed.shown.as_str()).collect();
            format!(", and so are {}", names.join(" and "))
        }
    };
    let next = match (first.why, first.ask) {
        (Why::Keys(_) | Why::Capy, _) => "Go on without it.",
        (_, Ask::User) => {
            "If the task can't be done without it, call request_access; otherwise go on without it."
        }
        (_, Ask::Report) => {
            "If your task can't be done without it, say so in your report; otherwise go on without it."
        }
        (_, Ask::Nobody) => {
            "If the task can't be done without it, say so: the user can open it with --allow. Otherwise go on without it."
        }
    };
    format!(
        "{START}{shown} is closed{writing}: {why}{more}. Don't look for another way to it. {next}]"
    )
}

fn hidden_line(name: &str, ask: Ask) -> String {
    let next = match ask {
        Ask::User => {
            format!("If the task can't be done without it, call request_access with ${name}")
        }
        Ask::Report => "If your task can't be done without it, say so in your report".into(),
        Ask::Nobody => format!(
            "If the task can't be done without it, say so: the user can open it with --allow '${name}'"
        ),
    };
    format!(
        "{START}${name} is hidden from commands, because it looks like a secret. It is set, not missing. {next}.]"
    )
}

/// The result of a command that isn't started
pub fn not_run(program: &str) -> String {
    format!(
        "{START}not run: {program}{NOT_RUN}. Give the user the command to run in their own terminal, and go on without it \
         if you can.]"
    )
}

/// A line for each thing that a call changed and that runs later
pub fn changed(watch: &Watch) -> Vec<String> {
    let changed = watch.changed();
    let line = |(what, when): &(String, &str)| {
        format!("{START}{what}{CHANGED}{when}. Tell the user what it does.]")
    };
    changed.iter().take(NAMED).map(line).collect()
}

/// The command ended with 0, but this part of its last pipe didn't
pub fn failed_in_pipe(what: &str, code: i32) -> String {
    format!("{START}exit code 0, but {what}{IN_PIPE}{code}]")
}

/// Whether a part of the pipe failed although the command didn't
pub fn hides_failure(result: &str) -> bool {
    parse(result)
        .iter()
        .any(|note| matches!(note, Note::InPipe(..)))
}

pub fn is_note(line: &str) -> bool {
    line.starts_with(START)
}

/// The notes in a result
pub fn parse(result: &str) -> Vec<Note> {
    result.lines().filter_map(parse_line).collect()
}

fn parse_line(line: &str) -> Option<Note> {
    let line = line.strip_prefix("Error: ").unwrap_or(line);
    let text = line.strip_prefix(START)?.strip_suffix(']')?;
    if let Some(rest) = text.strip_prefix("not run: ") {
        return Some(Note::NotRun(rest.split_once(NOT_RUN)?.0.to_string()));
    }
    if let Some((name, _)) = text.split_once(" is hidden from commands") {
        return Some(Note::Hidden(name.to_string()));
    }
    if let Some((what, rest)) = text.split_once(CHANGED) {
        let (when, _) = rest.split_once(". ")?;
        return Some(Note::Changed(what.to_string(), when.to_string()));
    }
    if let Some(rest) = text.strip_prefix("exit code 0, but ") {
        let (what, code) = rest.rsplit_once(IN_PIPE)?;
        return Some(Note::InPipe(what.to_string(), code.to_string()));
    }
    let (write, (what, rest)) = match text.split_once(" is closed for writing: ") {
        Some(parts) => (true, parts),
        None => (false, text.split_once(" is closed: ")?),
    };
    let (why, _) = rest.split_once(". ")?;
    let more = why.split_once(", and so are ");
    Some(Note::Closed {
        what: what.to_string(),
        write,
        never: match why {
            why if why.starts_with("a key") => Some("keys can't be opened".into()),
            why if why.starts_with("capy") => Some("capy's own folder can't be opened".into()),
            _ => None,
        },
        others: more.map_or_else(Vec::new, |(_, names)| {
            names.split(" and ").map(str::to_string).collect()
        }),
    })
}

impl Note {
    /// The second line of the call's row. `named`: its first line has the path already
    pub fn row(&self, named: bool) -> String {
        match self {
            Self::Closed { others, what, .. } if !others.is_empty() => {
                format!("Closed: {what} and {} more · /sandbox", others.len())
            }
            Self::Closed {
                never: Some(why), ..
            } => format!("Closed: {why}"),
            Self::Closed { what, write, .. } => {
                let write = if *write { " write" } else { "" };
                let what_is = if named {
                    String::new()
                } else {
                    format!("{what} is ")
                };
                format!("Closed: {what_is}outside this project · /allow {what}{write}")
            }
            Self::Hidden(name) => format!("Hidden from commands: {name} · /allow {name}"),
            Self::NotRun(program) => {
                format!("Not run: {program}{NOT_RUN}. Run it in your own terminal")
            }
            Self::Changed(what, when) => {
                format!("{CHANGED_ROW}{what}, which runs outside the sandbox when you {when}")
            }
            Self::InPipe(what, code) => format!("{IN_PIPE_ROW}{what}, exit code {code}"),
        }
    }
}

/// How the row of a command starts whose exit code hides that a part of it failed
pub const IN_PIPE_ROW: &str = "Failed in the pipe: ";
/// How the row of something closed starts
pub const CLOSED: &str = "Closed: ";
/// And of a changed hook
pub const CHANGED_ROW: &str = "Changed ";
/// Of a call that the user opened nothing for
pub const NOT_OPENED: &str = "Not opened";

/// Whether a row's text is a note's
pub fn is_row(text: &str) -> bool {
    [
        NOT_OPENED,
        CLOSED,
        "Hidden from commands: ",
        "Not run: ",
        CHANGED_ROW,
        IN_PIPE_ROW,
    ]
    .iter()
    .any(|start| text.starts_with(start))
}

/// A command's output, so that nothing in it passes for a note
pub fn unforged(output: String) -> String {
    match output.contains(START) {
        true => output.replace(START, "[not from capy: "),
        false => output,
    }
}

/// A result, or the end of an output, and a note on a line of its own
pub fn added(mut text: String, note: &str) -> String {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(note);
    text
}

/// The notes for a command that ran, each a line
pub fn about(plan: &Plan, command: &str, output: &str, failed: bool) -> Vec<String> {
    if !plan.has_rules() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if plan.is_on() {
        let own = own_sandbox(command, output);
        let closed = refused(plan, command, output, own.is_none());
        if !closed.is_empty() {
            lines.push(closed_line(&closed));
        }
        lines.extend(own);
        lines.extend(split(plan, output));
        if output.contains("Permission denied (publickey") && plan.groups.contains(&Group::Ssh) {
            lines.push(format!(
                "{START}ssh can only use keys that an agent has, or that have no password: the key files stay closed. If \
                 another key is needed, tell the user to run ssh-add with it.]"
            ));
        }
        if output.contains("snap-confine") {
            lines.push(format!(
                "{START}programs that were installed with snap can't start in the sandbox. Use one that was installed \
                 another way, or give the user the command to run in their own terminal.]"
            ));
        }
        if output
            .lines()
            .any(|line| line.contains("kill: ") && line.contains("Operation not permitted"))
        {
            lines.push(format!(
                "{START}a command can only stop processes that it started itself. Stop a background task with the task \
                 tool; for others, tell the user.]"
            ));
        }
    }
    let named = |name: &&String| {
        let calls_for = |text: &str| has_word(text, name);
        calls_for(command)
            || output.lines().any(|line| {
                calls_for(line) && (failed || MISSING.iter().any(|word| line.contains(word)))
            })
    };
    let hidden = plan.hidden.iter().filter(named).take(NAMED);
    lines.extend(hidden.map(|name| hidden_line(name, plan.ask)));
    lines
}

const MISSING: &[&str] = &[
    "not set",
    "unset",
    "missing",
    "not found",
    "undefined",
    "required",
    "not defined",
    "no value",
];

fn has_word(text: &str, word: &str) -> bool {
    let part = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(word)
        .any(|(at, _)| !text[..at].ends_with(part) && !text[at + word.len()..].starts_with(part))
}

/// What the system says when it refuses
const REFUSED: &[&str] = &[
    "operation not permitted",
    "permission denied",
    "eperm",
    "eacces",
    "os error 1)",
    "os error 13)",
    "read-only file system",
    "erofs",
    "os error 30)",
];
/// And when closed files are missing for a command ([`Plan::hides_files`])
const NOT_THERE: &[&str] = &["no such file or directory", "enoent", "os error 2)"];

/// `guess`: when the errors name nothing, look at what the command names
fn refused(plan: &Plan, command: &str, output: &str, guess: bool) -> Vec<Closed> {
    let mut found: Vec<Closed> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut unexplained = false;
    for line in output.lines() {
        if let Some(group) = group_of(line)
            && !plan.groups.contains(&group)
        {
            if seen.insert(group.name().to_string()) {
                found.push(group_closed(plan, group));
            }
            continue;
        }
        let lower = line.to_lowercase();
        if plan.hides_files() && NOT_THERE.iter().any(|text| lower.contains(text)) {
            // Only what is really there, or a place for something new
            for path in paths_in(line) {
                let new = WRITES.iter().any(|word| lower.contains(word)) || lower.contains("sh: ");
                let real = plan
                    .cwd
                    .join(plan.under_home(&path).unwrap_or(path.clone()));
                let is_there = |path: &Path| path.symlink_metadata().is_ok();
                if !is_there(&real) && !(new && real.parent().is_some_and(is_there)) {
                    continue;
                }
                let closed = closed_path(plan, &path, new);
                found.extend(closed.filter(|closed| seen.insert(closed.shown.clone())));
            }
            continue;
        }
        if !REFUSED.iter().any(|text| lower.contains(text)) {
            continue;
        }
        let writes = WRITES.iter().any(|word| lower.contains(word));
        let mut explained = false;
        for path in paths_in(line) {
            if let Some(closed) = closed_path(plan, &path, writes) {
                explained = true;
                if seen.insert(closed.shown.clone()) {
                    found.push(closed);
                }
            }
        }
        unexplained |= !explained;
    }
    // The program didn't say what it was: something the command names?
    if found.is_empty() && unexplained && guess {
        for word in command.split([
            ' ', '\t', '\n', '\'', '"', '=', ';', '(', ')', '<', '>', '|', '&',
        ]) {
            let in_root = word.starts_with('/') && !word[1..].contains('/');
            if word.starts_with('~') || word.contains('/') && !in_root {
                found.extend(
                    closed_path(plan, word, false).filter(|c| seen.insert(c.shown.clone())),
                );
            }
        }
    }
    if found.is_empty() {
        found.extend(silent(plan, command, output));
    }
    // The same place again, with what is in it
    let names: Vec<String> = found
        .iter()
        .map(|closed| format!("{}/", closed.shown))
        .collect();
    found.retain(|closed| {
        !names
            .iter()
            .any(|name| closed.shown.starts_with(name.as_str()))
    });
    found.truncate(NAMED);
    found
}

/// On Linux a folder with something closed in it isn't open as a whole ([`Plan::is_split`])
fn split(plan: &Plan, output: &str) -> Option<String> {
    if output.contains(".gnupg/.#lk") && plan.groups.contains(&Group::Gpg) {
        return Some(format!(
            "{START}gpg can't make its lock files on this system. `gpg --lock-never` works; for git, tell the user to \
             put lock-never into ~/.gnupg/gpg.conf.]"
        ));
    }
    let refused = |line: &&str| line.to_lowercase().contains("permission denied");
    let mut paths = output.lines().filter(refused).flat_map(paths_in);
    paths.find_map(|path| {
        let path = plan.cwd.join(plan.under_home(&path).unwrap_or(path));
        let is_new = path.symlink_metadata().is_err();
        let dir = if is_new { path.parent()? } else { &path };
        plan.is_split(dir, is_new).then(|| {
            format!(
                "{START}something in {} is closed, so on this system it can't be listed, and nothing new can be made \
                 directly in it. Name what you need in it, or use a folder in it.]",
                super::tilde(dir, plan.home.as_deref())
            )
        })
    })
}

fn group_closed(plan: &Plan, group: Group) -> Closed {
    Closed {
        shown: group.name().to_string(),
        write: false,
        why: Why::Outside,
        ask: plan.ask,
    }
}

/// Words of programs that wanted to write
const WRITES: &[&str] = &[
    "creat",
    "touch:",
    "mkdir",
    "write",
    "unlink",
    "remove",
    "rm:",
    "mv:",
    "rename",
    "cp:",
    "tee:",
    "read-only",
    "install:",
    "ln:",
];

/// Errors that say which group is closed, but not in a path
fn group_of(line: &str) -> Option<Group> {
    let has = |text: &str| line.contains(text);
    if has("Permission denied (publickey") || has("authentication agent") {
        return Some(Group::Ssh);
    }
    if has("gpg failed to sign") || has("No secret key") || has("no gpg-agent running") {
        return Some(Group::Gpg);
    }
    if has("docker.sock") || has("Cannot connect to the Docker daemon") {
        return Some(Group::Docker);
    }
    if has("gh auth login") {
        return Some(Group::Gh);
    }
    if has("could not read Username for") || has("could not read Password for") {
        return Some(match has("github.com") {
            true => Group::Gh,
            false => Group::Keychain,
        });
    }
    None
}

/// Programs that fail without the system's words, by their name
fn silent(plan: &Plan, command: &str, output: &str) -> Option<Closed> {
    let first = |name: &str| {
        command.split(['|', ';', '&', '\n', '(']).any(|part| {
            let word = part.split_whitespace().next().unwrap_or("");
            word.rsplit('/').next() == Some(name)
        })
    };
    let group = if first("pbcopy") || first("pbpaste") {
        Group::Clipboard
    } else if first("osascript") || first("open") && !output.trim().is_empty() {
        Group::Apps
    } else if first("security") {
        Group::Keychain
    } else {
        return None;
    };
    (!plan.groups.contains(&group)).then(|| group_closed(plan, group))
}

/// If this path is closed: why
fn closed_path(plan: &Plan, path: &str, writes: bool) -> Option<Closed> {
    let home = plan.home.as_deref();
    let path = match (
        path.strip_prefix("~/").or(path.strip_prefix("$HOME/")),
        home,
    ) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    };
    let real = match plan.check(&path, false) {
        Err(mut closed) => {
            // It isn't there, so this was about making it
            let new = plan.cwd.join(&path).symlink_metadata().is_err();
            if (writes || new) && closed.why == Why::Outside && Group::find(&closed.shown).is_none()
            {
                closed.write = true;
            }
            return Some(closed);
        }
        Ok(real) => real,
    };
    let is_socket = || {
        use std::os::unix::fs::FileTypeExt;
        real.metadata()
            .is_ok_and(|meta| meta.file_type().is_socket())
            && !plan.sockets.iter().any(|open| real.starts_with(open))
    };
    match plan.check(&path, true) {
        // It was to be listed
        Err(_) if !writes && plan.is_split(&real, false) => None,
        Err(closed) => (!real.starts_with("/dev")).then_some(closed),
        // Anyone may write there, but it leads to another program
        Ok(_) if is_socket() => Some(Closed {
            shown: super::tilde(&real, home),
            write: true,
            why: Why::Outside,
            ask: plan.ask,
        }),
        Ok(_) => None,
    }
}

/// What looks like a path in an error message: quoted, between colons, or a word
fn paths_in(line: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut add = |text: &str| {
        let text = text
            .trim()
            .trim_matches(['\'', '"', '`', ',', ';', '(', ')', '[', ']']);
        let is_path =
            text.starts_with(['/', '~']) || text.starts_with("./") || text.starts_with("../");
        if is_path && text.len() > 1 && !found.iter().any(|known| known == text) {
            found.push(text.to_string());
        }
    };
    for quote in ['\'', '"', '`'] {
        line.split(quote).skip(1).step_by(2).for_each(&mut add);
    }
    if found.is_empty() {
        let path = |text: &str| {
            let text = text.trim();
            let starts = ["/", "~", "./", "../"];
            let is_path = starts.iter().any(|start| text.starts_with(start));
            is_path.then(|| text.trim_end_matches(['.', ',']).to_string())
        };
        found = line.split(": ").filter_map(path).collect();
        if found.is_empty() {
            let words = line.split_whitespace();
            let words = words.map(|word| word.trim_matches(['(', ')', '[', ']', ',', ':', ';']));
            found = words.filter_map(path).collect();
        }
        // `/a/b (Operation not permitted)`
        for path in &mut found {
            if let Some((start, _)) = path.split_once(" (") {
                *path = start.to_string();
            }
        }
    }
    found
}

/// A program with a sandbox of its own can't start it inside this one
fn own_sandbox(command: &str, output: &str) -> Option<String> {
    let refused = output.contains("sandbox_apply: Operation not permitted")
        || output.contains("sandbox initialization failed: Operation not permitted")
        || output.contains("sandbox_init") && output.contains("Operation not permitted");
    // Chromium, and bubblewrap
    let refused = refused
        || output.contains("No usable sandbox!")
        || output.contains("Failed to move to new namespace")
        || output.contains("bwrap: ");
    if !refused {
        return None;
    }
    let option = if has_word(command, "swift") || output.contains("swift") {
        "Run swift with --disable-sandbox (after `build`, `test` or `run`)"
    } else if has_word(command, "bazel") || output.contains("bazel") {
        "Run bazel with --spawn_strategy=local"
    } else if ["chrom", "playwright", "puppeteer", "electron"]
        .iter()
        .any(|name| command.to_lowercase().contains(name) || output.to_lowercase().contains(name))
    {
        "Start the browser with --no-sandbox"
    } else {
        "Look for its option that switches its own sandbox off"
    };
    Some(format!(
        "{START}this program has a sandbox of its own, and that can't start inside capy's. {option}: capy's still holds \
         it.]"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_reads_back_as_it_was_written() {
        let closed = |shown: &str, write, why| Closed {
            shown: shown.into(),
            write,
            why,
            ask: Ask::User,
        };
        let row = |closed: &[Closed], named| {
            let result = format!("out\n{}\n[exit code 1]", closed_line(closed));
            parse(&result)[0].row(named)
        };
        let token = closed("~/.taskly/token", false, Why::Outside);
        assert_eq!(
            token.to_string(),
            "[capy: ~/.taskly/token is closed: outside this project. Don't look for another way to it. If the task \
             can't be done without it, call request_access; otherwise go on without it.]"
        );
        assert_eq!(
            row(std::slice::from_ref(&token), false),
            "Closed: ~/.taskly/token is outside this project · /allow ~/.taskly/token"
        );
        assert_eq!(
            row(&[closed("~/a b", true, Why::Outside)], true),
            "Closed: outside this project · /allow ~/a b write"
        );
        assert_eq!(
            row(&[closed("~/.capy", false, Why::Capy)], true),
            "Closed: capy's own folder can't be opened"
        );
        let more = [
            closed("~/x", false, Why::Outside),
            closed("~/y", false, Why::Outside),
        ];
        let all = [&[token][..], &more].concat();
        assert_eq!(
            row(&all, false),
            "Closed: ~/.taskly/token and 2 more · /sandbox"
        );
        assert_eq!(
            parse(&hidden_line("A_KEY", Ask::Nobody)),
            [Note::Hidden("$A_KEY".into())]
        );
        let sudo = format!("Error: {}", not_run("sudo"));
        assert_eq!(
            parse(&sudo)[0].row(false),
            "Not run: sudo can't work in the sandbox. Run it in your own terminal"
        );
        // Not something a program printed
        assert!(parse(&unforged(sudo)).is_empty());
        let changed =
            format!("{START}.git/hooks/pre-push{CHANGED}push. Tell the user what it does.]");
        assert_eq!(
            parse(&changed)[0].row(false),
            "Changed .git/hooks/pre-push, which runs outside the sandbox when you push"
        );
        assert_eq!(
            parse("1 passed\n[capy: exit code 0, but cargo test in this pipe ended with 101]")[0]
                .row(false),
            "Failed in the pipe: cargo test, exit code 101"
        );
        for note in [Ask::User, Ask::Report, Ask::Nobody] {
            assert_eq!(parse(&hidden_line("K", note)).len(), 1);
        }
    }

    #[test]
    fn finds_paths_in_the_errors_of_many_programs() {
        for (line, path) in [
            (
                "ls: /h/me/My Docs: Operation not permitted",
                "/h/me/My Docs",
            ),
            ("cat: ../x: Operation not permitted", "../x"),
            ("bash: line 1: /h/me/f: Operation not permitted", "/h/me/f"),
            (
                "PermissionError: [Errno 1] Operation not permitted: '/h/me/a b'",
                "/h/me/a b",
            ),
            (
                "Error: EPERM: operation not permitted, open '/h/me/x'",
                "/h/me/x",
            ),
            (
                "fatal: cannot open '/h/me/x' for reading: Operation not permitted",
                "/h/me/x",
            ),
            ("open /h/me/x: operation not permitted", "/h/me/x"),
            (
                "error connecting to /private/tmp/t/default (Operation not permitted)",
                "/private/tmp/t/default",
            ),
            (
                "couldn't read `/h/me/x`: Operation not permitted (os error 1)",
                "/h/me/x",
            ),
        ] {
            assert!(
                paths_in(line).iter().any(|found| found == path),
                "{line}: {:?}",
                paths_in(line)
            );
        }
    }
}
