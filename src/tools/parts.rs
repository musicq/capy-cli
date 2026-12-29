//! How the parts of a command belong together: lists, pipes and groups. For the question whose exit code is the one that
//! bash reports.
//!
//! It stands on the reader of risk.rs and knows less than bash: a command with `if`, a loop, a heredoc or anything else
//! that isn't here has no parts. So does one that bash would refuse, as its message would show what shell.rs puts in
//! front of the command.

use std::ops::Range;

use super::risk::{Mark, Reader, Segment, command_name, first_plain, is_assignment};

/// The longest name of a part, for people and in a result
const NAME: usize = 40;

/// The parts of the last pipe in a command, if bash ends with that. `bash -c` keeps the status of each of them
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pipe(Vec<Part>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Part {
    /// As it was typed
    name: String,
    /// It says no with 1: `grep` that finds nothing
    answers: bool,
}

impl Pipe {
    /// None: there is none, or capy can't be sure what its status would be
    pub fn of(command: &str) -> Option<Self> {
        // The last argument of the command before is one of shell.rs then. And bash looks for options in a command that
        // begins like one
        if command.contains("$_") || command.contains("${_") || command.starts_with(['-', '+']) {
            return None;
        }
        let parts = Parts::of(command)?;
        if !parts.commands.iter().all(leaves_bash_alone) {
            return None;
        }
        let items = &parts.list.0;
        let last = items.last()?;
        let before = items.len().checked_sub(2).map(|i| items[i].next);
        // After `a | b ||` the last one may be the one before
        if last.next == Next::Background || before == Some(Next::Or) || last.pipe.len() < 2 {
            return None;
        }
        let part = |unit: &Unit| Part {
            name: parts.name(unit),
            answers: parts.answers(unit),
        };
        Some(Self(last.pipe.iter().map(part).collect()))
    }

    /// The first part that failed although the last one didn't, and its exit code. `statuses` is what bash says
    pub fn failed(&self, statuses: &str) -> Option<(&str, i32)> {
        let statuses = statuses.split_whitespace().map(str::parse);
        let statuses: Vec<i32> = statuses.collect::<Result<_, _>>().ok()?;
        if statuses.len() != self.0.len() {
            return None;
        }
        let (_, parts) = self.0.split_last()?;
        let mut parts = parts.iter().zip(statuses);
        let failed = |(part, status): &(&Part, i32)| match *status {
            // SIGPIPE: the next part had enough
            0 | 141 => false,
            1 => !part.answers,
            _ => true,
        };
        let (part, status) = parts.find(failed)?;
        Some((&part.name, status))
    }
}

/// Not one that puts another program in the place of bash, takes the trap of shell.rs or prints it
fn leaves_bash_alone(command: &Simple) -> bool {
    let is_before =
        |word: &&String| is_assignment(word) || matches!(word.as_str(), "builtin" | "command");
    let before = command.words.iter().take_while(is_before).count();
    let words = &command.words[before..];
    match words.first().map(String::as_str) {
        Some("trap") => false,
        Some("exec") => only_redirects(&words[1..]),
        Some("set") => !words
            .iter()
            .any(|word| word == "verbose" || word.starts_with('-') && word.contains('v')),
        _ => true,
    }
}

/// Whether 1 is an answer of this program, and not a failure
pub(super) fn answers(words: &[String]) -> bool {
    match command_name(words) {
        Some("git") => {
            let at = words.iter().position(|word| word.ends_with("git"));
            let args = at.map_or(&[][..], |at| &words[at + 1..]);
            matches!(first_plain(args), Some("diff" | "grep"))
        }
        Some(name) => matches!(
            name,
            "grep" | "egrep" | "fgrep" | "zgrep" | "rg" | "pgrep" | "diff" | "cmp" | "test" | "["
        ),
        None => false,
    }
}

/// A command, taken apart
pub(super) struct Parts {
    chars: Vec<char>,
    pub commands: Vec<Simple>,
    pub list: List,
}

/// A simple command: its words, and where it is
pub(super) struct Simple {
    pub words: Vec<String>,
    at: Range<usize>,
}

/// `a; b && c`
pub(super) struct List(pub Vec<Item>);

pub(super) struct Item {
    /// More than one with `|` between them
    pub pipe: Vec<Unit>,
    pub next: Next,
}

/// What follows an item
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Next {
    End,
    And,
    Or,
    /// `;` or a new line
    Then,
    Background,
}

pub(super) enum Unit {
    /// The command with this index
    Simple(usize),
    /// In ( ) or { }, from here to there
    Group(List, Range<usize>),
}

/// Words that begin or go on with something this doesn't know
const UNKNOWN: &[&str] = &[
    "!", "}", "if", "then", "elif", "else", "fi", "for", "while", "until", "do", "done", "case",
    "esac", "select", "function", "in", "coproc", "time", "{", "[[", "]]",
];

impl Parts {
    pub fn of(command: &str) -> Option<Self> {
        let reader = Reader::read(command).ok()?;
        let mut commands = Vec::new();
        let tokens = tokens(&reader, &mut commands)?;
        let list = list(&mut tokens.into_iter().peekable(), None)?;
        Some(Self {
            chars: reader.chars,
            commands,
            list,
        })
    }

    /// Whether 1 is an answer of its last program
    pub fn answers(&self, unit: &Unit) -> bool {
        match unit {
            Unit::Simple(at) => answers(&self.commands[*at].words),
            Unit::Group(list, _) => {
                let last = list.0.last().and_then(|item| item.pipe.last());
                last.is_some_and(|unit| self.answers(unit))
            }
        }
    }

    pub fn name(&self, unit: &Unit) -> String {
        let at = match unit {
            Unit::Simple(at) => &self.commands[*at].at,
            Unit::Group(_, at) => at,
        };
        name(&self.chars[at.clone()])
    }
}

/// A part as it was typed, without where its output goes
pub(super) fn name(typed: &[char]) -> String {
    let text: String = typed.iter().collect();
    // Up to the last quote everything stays: a `>` may be text there
    let quoted = text.rfind(['"', '\'', '\\', ')', '}']);
    let (quoted, rest) = text.split_at(quoted.map_or(0, |at| at + 1));
    let mut words: Vec<&str> = rest.split_whitespace().collect();
    while let Some((last, before)) = words.split_last() {
        if redirects(last) == Some(true) {
            words.pop();
        } else if before
            .last()
            .is_some_and(|word| redirects(word) == Some(false))
        {
            words.truncate(before.len() - 1);
        } else {
            break;
        }
    }
    // `log 2>&1` right after a quote belongs to that
    let gap = if rest.starts_with(char::is_whitespace) {
        " "
    } else {
        ""
    };
    let name = format!("{quoted}{gap}{}", words.join(" "));
    let name: Vec<&str> = name.split_whitespace().collect();
    short(&name.join(" "))
}

fn short(text: &str) -> String {
    if text.chars().count() <= NAME {
        return text.to_string();
    }
    let cut: String = text.chars().take(NAME - 1).collect();
    format!("{}…", cut.trim_end())
}

/// Whether this word says where output goes: Some(true) with the place, Some(false) when that is the next word
fn redirects(word: &str) -> Option<bool> {
    let word = word.trim_start_matches(|c: char| c.is_ascii_digit());
    let word = word.strip_prefix('&').unwrap_or(word);
    let place = word.strip_prefix(['>', '<'])?;
    Some(!place.trim_start_matches(['>', '&', '|', '<']).is_empty())
}

/// Marks, with { } taken out of the words
enum Token {
    Command(usize),
    Open(char, usize),
    Close(char, usize),
    /// Where the output of a group goes: its end
    Redirect(usize),
    Pipe,
    Next(Next),
    Newline,
}

fn tokens(reader: &Reader, commands: &mut Vec<Simple>) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    for mark in &reader.marks {
        let token = match *mark {
            Mark::Command(at) => {
                let command = &reader.segments[at];
                let after_group = matches!(tokens.last(), Some(Token::Close('(', _)));
                if after_group {
                    tokens.push(Token::Redirect(command.at.end));
                    only_redirects(&command.words).then_some(())?;
                } else {
                    let simple = simple(command, &reader.chars, &mut tokens)?;
                    if let Some(simple) = simple {
                        tokens.push(Token::Command(commands.len()));
                        commands.push(simple);
                    }
                }
                continue;
            }
            Mark::Pipe => Token::Pipe,
            // bash 3.2, the one of macOS, doesn't know it
            Mark::PipeBoth => return None,
            Mark::And => Token::Next(Next::And),
            Mark::Or => Token::Next(Next::Or),
            Mark::Background => Token::Next(Next::Background),
            Mark::Semicolon => Token::Next(Next::Then),
            Mark::Newline => Token::Newline,
            Mark::Open(at) => Token::Open('(', at),
            Mark::Close(at) => Token::Close('(', at + 1),
        };
        tokens.push(token);
    }
    Some(tokens)
}

/// The simple command in this segment, if there is one, after what is at the edge of a group: { and } are words for the
/// reader. The outer None: it isn't one
fn simple(segment: &Segment, chars: &[char], tokens: &mut Vec<Token>) -> Option<Option<Simple>> {
    let mut words = &segment.words[..];
    let mut at = segment.at.clone();
    if words[0] == "}" {
        tokens.push(Token::Close('{', at.end));
        return only_redirects(&words[1..]).then_some(None);
    }
    while words.first().is_some_and(|word| word == "{") {
        tokens.push(Token::Open('{', at.start));
        words = &words[1..];
        at.start += 1;
        while at.start < at.end && chars[at.start].is_whitespace() {
            at.start += 1;
        }
    }
    if words.is_empty() {
        return Some(None);
    }
    // `time` is a word of bash too, and wants a command
    let options = |word: &&String| words[0] == "time" && word.starts_with('-');
    let mut rest = words
        .iter()
        .skip(usize::from(words[0] == "time"))
        .skip_while(options);
    // It may stand right before a `>`
    let first = rest.next()?.split(['>', '<']).next()?;
    if UNKNOWN.contains(&first) {
        return None;
    }
    if !redirects_well(words) {
        return None;
    }
    let words = words.to_vec();
    Some(Some(Simple { words, at }))
}

/// Whether each `>` has a place. Bash doesn't take the others, and not all that this refuses is wrong
fn redirects_well(words: &[String]) -> bool {
    let mut words = words.iter().peekable();
    while let Some(word) = words.next() {
        let after = word.trim_start_matches(|c| !matches!(c, '<' | '>'));
        let place = after.trim_start_matches(['<', '>']);
        // After a # it is a comment
        let is_odd = place.contains(['<', '>'])
            || !after.is_empty() && place.starts_with('#')
            || word.ends_with(">&")
            || word.ends_with("<&");
        let wants_one = !after.is_empty() && place.is_empty();
        let has_one = |next: &&String| redirects(next).is_none();
        if is_odd || wants_one && !words.peek().is_some_and(has_one) {
            return false;
        }
    }
    true
}

fn only_redirects(words: &[String]) -> bool {
    if !redirects_well(words) {
        return false;
    }
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match redirects(word) {
            Some(true) => {}
            Some(false) if words.next().is_some() => {}
            _ => return false,
        }
    }
    true
}

type Tokens = std::iter::Peekable<std::vec::IntoIter<Token>>;

/// Up to the end of the group that `open` began, or of the command. None: bash wouldn't take it
fn list(tokens: &mut Tokens, open: Option<char>) -> Option<List> {
    let mut items: Vec<Item> = Vec::new();
    loop {
        newlines(tokens);
        let goes_on = items.last().map(|item| item.next);
        let is_end = match tokens.peek() {
            None => open.is_none(),
            Some(Token::Close(with, _)) => Some(*with) == open,
            _ => false,
        };
        if is_end {
            // `a &&` wants something
            let ended = !matches!(goes_on, None | Some(Next::And | Next::Or));
            return ended.then_some(List(items));
        }
        let mut pipe = vec![unit(tokens)?];
        while matches!(tokens.peek(), Some(Token::Pipe)) {
            tokens.next();
            newlines(tokens);
            pipe.push(unit(tokens)?);
        }
        let next = match tokens.peek() {
            None | Some(Token::Close('(', _)) => Next::End,
            Some(Token::Newline) => Next::Then,
            Some(Token::Next(next)) => *next,
            Some(_) => return None,
        };
        if next != Next::End {
            tokens.next();
        }
        items.push(Item { pipe, next });
    }
}

fn newlines(tokens: &mut Tokens) {
    while matches!(tokens.peek(), Some(Token::Newline)) {
        tokens.next();
    }
}

fn unit(tokens: &mut Tokens) -> Option<Unit> {
    match tokens.next()? {
        Token::Command(at) => Some(Unit::Simple(at)),
        Token::Open(with, start) => {
            let list = list(tokens, Some(with))?;
            let Some(Token::Close(_, mut end)) = tokens.next() else {
                return None;
            };
            if let Some(Token::Redirect(after)) = tokens.peek() {
                end = *after;
                tokens.next();
            }
            Some(Unit::Group(list, start..end))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(command: &str) -> Vec<String> {
        let pipe = Pipe::of(command);
        let parts = pipe.map(|pipe| pipe.0).unwrap_or_default();
        parts.into_iter().map(|part| part.name).collect()
    }

    #[test]
    fn the_last_pipe_has_its_parts() {
        for (command, parts) in [
            ("cargo test | tail -5", &["cargo test", "tail -5"][..]),
            ("cargo test 2>&1 | tail -5", &["cargo test", "tail -5"]),
            ("cd a && make 2> log |\n cat # yes", &["make", "cat"]),
            ("a | b; c | d;\n", &["c", "d"]),
            ("a | b && c | d", &["c", "d"]),
            ("a || b && c | d", &["c", "d"]),
            ("(cd a && make) 2>&1 | cat", &["(cd a && make)", "cat"]),
            ("{ a; b; } > x | cat", &["{ a; b; }", "cat"]),
            ("{ a | b; } | cat", &["{ a | b; }", "cat"]),
            ("CI=1 npm test | cat", &["CI=1 npm test", "cat"]),
            ("grep 'a > b' x | cat", &["grep 'a > b' x", "cat"]),
            ("echo \"$(a | b)\" >x | cat", &["echo \"$(a | b)\"", "cat"]),
            ("docker exec x make | cat", &["docker exec x make", "cat"]),
            ("exec 2>&1; make | cat", &["make", "cat"]),
            ("set -euo pipefail; make | cat", &["make", "cat"]),
        ] {
            assert_eq!(names(command), parts, "{command}");
        }
        let long = format!("make {} | cat", "x".repeat(50));
        assert_eq!(names(&long)[0].chars().count(), NAME);
    }

    #[test]
    fn what_isnt_sure_has_none() {
        for command in [
            "cargo test",
            "a | b && c",
            "a | b || c | d",
            "a | b &",
            "(a | b)",
            "! a | b",
            "for x in a; do a | b; done",
            "if a; then b; fi | c",
            "cat <<X | b\nX",
            "exec a | b; exec c; a | b",
            "trap x EXIT; a | b",
            "builtin trap x EXIT; a | b",
            "set -v; a | b",
            "echo $_ | b",
        ] {
            assert_eq!(names(command), [""; 0], "{command}");
        }
    }

    /// Its message has the whole first line, and so what stands in front of the command there
    #[test]
    fn what_bash_doesnt_take_has_none() {
        for command in [
            "a | | b",
            "a | b )",
            "( | b",
            "a | b | ",
            "| a | b",
            "; a | b",
            "a | b ;; c",
            "a & ; b | c",
            "a > | b",
            "a >| b",
            "a |& b",
            "() | b",
            "f() { a; } | b",
            "x=(a | b",
            "a | }",
            "{ } | b",
            "(a) b | c",
            "a | (b) c",
            "{ a; } b | c",
            "a && ; b | c",
            "a | 'b",
            "(a | b",
            "a | then",
            "in | b",
            "time | b",
            "time -p if | b",
            "a > > x | b",
            "a >#x | b",
            "a >x>&2 | b",
            "(a) > >x | b",
            "case>x | b",
            "- a | b",
            "[[ a | b",
        ] {
            assert_eq!(names(command), [""; 0], "{command}");
        }
    }

    #[test]
    fn a_part_that_failed_is_told_apart_from_one_that_had_enough_or_says_no() {
        let failed = |command: &str, statuses: &str| {
            let pipe = Pipe::of(command).unwrap();
            pipe.failed(statuses)
                .map(|(name, code)| format!("{name}: {code}"))
        };
        assert_eq!(failed("make 2>&1 | tail", "2 0\n").unwrap(), "make: 2");
        assert_eq!(failed("a | b | c", "0 3 0").unwrap(), "b: 3");
        assert_eq!(failed("a | b", "0 0"), None);
        // The last one's is the exit code
        assert_eq!(failed("a | b", "0 1"), None);
        assert_eq!(failed("yes | head -1", "141 0"), None);
        assert_eq!(failed("grep a b | wc -l", "1 0"), None);
        assert_eq!(failed("grep a b | wc -l", "2 0").unwrap(), "grep a b: 2");
        assert_eq!(failed("git diff --exit-code | cat", "1 0"), None);
        assert_eq!(failed("(cd x; grep a b) | wc -l", "1 0"), None);
        assert_eq!(failed("git push | cat", "1 0").unwrap(), "git push: 1");
        // Nothing came, or not from this
        for statuses in ["", "1", "1 0 0", "x 0"] {
            assert_eq!(failed("a | b", statuses), None);
        }
    }
}
