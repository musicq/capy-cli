//! Whether a command is a check, one that tests or builds something (docs/design/production.md, section 7).
//!
//! It is a guess from the words. A wrong one should be an omission, never a ✓ that isn't true: exit code 0 only counts
//! where bash can't give it although the check failed.

use super::parts::{List, Next, Parts, Pipe, Unit, answers, name};
use super::risk::{
    INTERPRETERS, KEYWORDS, Reader, SHELLS, WRAPPERS, basename, first_plain, is_assignment,
};

/// The last part of a command that looks like a check
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// As it was typed, shortened
    pub shown: String,
    /// Exit code 0 says that it went well. Not in `cargo test; ls`
    is_sure: bool,
    /// Exit code 1 may come from what reads its output, and be no failure: `cargo test | grep FAILED`
    is_read: bool,
}

/// How a command ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Code(i32),
    /// With 0, but a part of its pipe failed
    Hidden,
    /// By a signal, or capy stopped it because it took too long or asked for something
    Badly,
    /// It goes on as this background task
    Task(u64),
    /// It never began
    NotRun,
}

impl Check {
    pub fn of(command: &str) -> Option<Self> {
        match Parts::of(command) {
            Some(parts) => {
                let is_told = Pipe::of(command).is_some();
                last_check(&parts, &parts.list, is_told)
            }
            // capy can't tell what its exit code means
            None => {
                let reader = Reader::read(command).ok()?;
                let mut segments = reader.segments.iter().rev().filter(|s| !s.nested);
                let last = segments.find(|s| looks_like_one(&s.words).is_some())?;
                let shown = name(&reader.chars[last.at.clone()]);
                let mut shown = shown.as_str();
                // `do cargo test`
                while let Some((first, rest)) = shown.split_once(' ')
                    && KEYWORDS.contains(&first)
                {
                    shown = rest;
                }
                Some(Self {
                    shown: shown.to_string(),
                    is_sure: false,
                    is_read: false,
                })
            }
        }
    }

    /// None: nobody can tell
    pub fn passed(&self, ended: Ended) -> Option<bool> {
        match ended {
            Ended::Code(0) => self.is_sure.then_some(true),
            Ended::Code(1) if self.is_read => None,
            Ended::Task(_) | Ended::NotRun => None,
            Ended::Code(_) | Ended::Hidden | Ended::Badly => Some(false),
        }
    }
}

/// `is_told`: a failure in the last pipe of the list doesn't stay hidden ([`Pipe::failed`])
fn last_check(parts: &Parts, list: &List, is_told: bool) -> Option<Check> {
    let items = &list.0;
    for (i, item) in items.iter().enumerate().rev() {
        let is_last = i + 1 == items.len();
        let options = Options::before(parts, list, i);
        for (k, unit) in item.pipe.iter().enumerate().rev() {
            let found = match unit {
                Unit::Simple(at) => {
                    looks_like_one(&parts.commands[*at].words).map(|is_sure| Check {
                        shown: parts.name(unit),
                        is_sure,
                        is_read: false,
                    })
                }
                Unit::Group(list, _) => last_check(parts, list, false),
            };
            let Some(mut check) = found else {
                continue;
            };
            let after = &item.pipe[k + 1..];
            let in_pipe = after.is_empty()
                || options.pipefail
                || is_last && is_told && after.iter().all(|unit| reads_all(parts, unit));
            let before = i.checked_sub(1).map(|i| items[i].next);
            // Each one after it ran only because this went well
            let is_chain = before != Some(Next::Or)
                && item.next != Next::Background
                && items[i..items.len() - 1]
                    .iter()
                    .all(|item| item.next == Next::And);
            let stops = options.errexit
                && matches!(before, None | Some(Next::Then))
                && matches!(item.next, Next::Then | Next::End);
            check.is_sure &= in_pipe && (is_chain || stops);
            let last = after.last();
            check.is_read |= last.is_some_and(|unit| parts.answers(unit));
            return Some(check);
        }
    }
    None
}

/// What `set` turned on
struct Options {
    errexit: bool,
    pipefail: bool,
}

impl Options {
    fn before(parts: &Parts, list: &List, item: usize) -> Self {
        let mut options = Self {
            errexit: false,
            pipefail: false,
        };
        for item in &list.0[..item] {
            let [Unit::Simple(at)] = item.pipe[..] else {
                continue;
            };
            let words = &parts.commands[at].words;
            if words[0] != "set" {
                continue;
            }
            if words.iter().any(|word| word.starts_with('+')) {
                options.errexit = false;
                options.pipefail = false;
                continue;
            }
            let has = |name: &str| words.iter().any(|word| word == name);
            let short = |word: &String| word.starts_with('-') && word.contains('e');
            options.errexit |= has("errexit") || words.iter().any(short);
            options.pipefail |= has("pipefail");
        }
        options
    }
}

/// Whether it reads to the end. After `head` the check may not have come to its own
fn reads_all(parts: &Parts, unit: &Unit) -> bool {
    let Unit::Simple(at) = unit else {
        return false;
    };
    let words = &parts.commands[*at].words;
    let Some((name, args)) = program(words) else {
        return false;
    };
    // `grep -q` and `grep -m 1` stop at the first line they find
    let stops = |arg: &String| {
        arg.starts_with("--quiet")
            || arg.starts_with("--max")
            || !arg.starts_with("--") && arg.starts_with('-') && arg.contains(['q', 'm'])
    };
    match name {
        "tail" | "cat" | "tee" | "sort" | "uniq" | "wc" | "tr" | "cut" => true,
        _ => answers(words) && !args.iter().any(stops),
    }
}

/// Words of commands that check
const WORDS: &[&str] = &[
    "test",
    "tests",
    "unittest",
    "nextest",
    "ctest",
    "pytest",
    "tox",
    "spec",
    "specs",
    "rspec",
    "jest",
    "vitest",
    "mocha",
    "check",
    "checks",
    "typecheck",
    "shellcheck",
    "mypy",
    "pyright",
    "vet",
    "verify",
    "validate",
    "lint",
    "eslint",
    "clippy",
    "build",
    "builds",
    "compile",
    "make",
    "ninja",
    "xcodebuild",
    "tsc",
    "rustc",
    "javac",
    "gcc",
    "clang",
];

/// Programs that only look, or move something, whatever words come after them
const OTHERS: &[&str] = &[
    "[",
    ":",
    ".",
    "ag",
    "alias",
    "awk",
    "basename",
    "cat",
    "cd",
    "chmod",
    "chown",
    "cmp",
    "code",
    "cp",
    "curl",
    "cut",
    "date",
    "declare",
    "df",
    "diff",
    "dirname",
    "du",
    "echo",
    "egrep",
    "exit",
    "export",
    "false",
    "fd",
    "fgrep",
    "file",
    "find",
    "gh",
    "git",
    "grep",
    "head",
    "jq",
    "kill",
    "less",
    "ln",
    "ls",
    "lsof",
    "mkdir",
    "more",
    "mv",
    "mysql",
    "nano",
    "open",
    "pgrep",
    "pkill",
    "popd",
    "printenv",
    "printf",
    "ps",
    "psql",
    "pushd",
    "pwd",
    "read",
    "readlink",
    "realpath",
    "redis-cli",
    "return",
    "rg",
    "rm",
    "rmdir",
    "rsync",
    "scp",
    "sed",
    "set",
    "sleep",
    "sort",
    "source",
    "sqlite3",
    "ssh",
    "stat",
    "tail",
    "tar",
    "tee",
    "test",
    "touch",
    "tr",
    "tree",
    "true",
    "type",
    "uniq",
    "unset",
    "unzip",
    "vim",
    "wait",
    "wc",
    "wget",
    "which",
    "yq",
    "zip",
];

/// Of [`OTHERS`], those that change nothing
const READS: &[&str] = &[
    "[", ":", "ag", "basename", "cat", "cd", "cmp", "cut", "date", "df", "diff", "dirname", "du",
    "echo", "egrep", "false", "fgrep", "file", "grep", "head", "jq", "ls", "lsof", "pgrep",
    "printf", "ps", "pwd", "readlink", "realpath", "rg", "sleep", "stat", "tail", "test", "tr",
    "tree", "true", "type", "uniq", "wc", "which",
];

/// They fetch something, and the words after that are its name
const MANAGERS: &[&str] = &[
    "apt", "apt-get", "brew", "bun", "cargo", "composer", "gem", "go", "npm", "pip", "pip3",
    "pnpm", "poetry", "uv", "yarn",
];
const FETCH: &[&str] = &[
    "add",
    "ci",
    "get",
    "i",
    "info",
    "install",
    "remove",
    "search",
    "uninstall",
    "update",
    "upgrade",
    "view",
];

/// Whether this simple command is a check. Some(false): exit code 0 of it doesn't say that it went well
fn looks_like_one(words: &[String]) -> Option<bool> {
    let (name, args) = program(words)?;
    if OTHERS.contains(&name) {
        return None;
    }
    let is_help = |arg: &String| {
        matches!(
            arg.as_str(),
            "--help" | "-h" | "help" | "--version" | "clean"
        )
    };
    if args.iter().any(is_help) {
        return None;
    }
    let first = first_plain(args);
    if MANAGERS.contains(&name) && first.is_some_and(|first| FETCH.contains(&first)) {
        return None;
    }
    // Any program may be behind this
    if matches!(name, "cargo" | "go") && first == Some("run") {
        return None;
    }
    if INTERPRETERS.contains(&name) {
        let code = args.iter().position(|arg| {
            let is_short = arg.starts_with('-') && !arg.starts_with("--");
            is_short && arg.contains(['c', 'e'])
        });
        if let Some(at) = code {
            let code = args.get(at + 1).filter(|_| SHELLS.contains(&name))?;
            return Check::of(code).map(|check| check.is_sure);
        }
        // The script, and what it is to do: `python manage.py test`
        let plain = args.iter().filter(|arg| !arg.starts_with('-'));
        return plain.take(2).any(|arg| has_word(arg)).then_some(true);
    }
    // A file or a value isn't what it does
    let says = |arg: &&String| !arg.contains(['/', '.', '=']);
    let is_one = has_word(name) || args.iter().filter(says).any(|arg| has_word(arg));
    is_one.then_some(true)
}

fn has_word(text: &str) -> bool {
    let mut words = text.split(|c: char| !c.is_ascii_alphabetic());
    words.any(|word| WORDS.contains(&word.to_ascii_lowercase().as_str()))
}

/// The program that runs, and its arguments
fn program(words: &[String]) -> Option<(&str, &[String])> {
    let mut is_wrapped = false;
    for (i, word) in words.iter().enumerate() {
        // `timeout 60 cargo test`
        let is_wrappers = is_wrapped && word.starts_with(|c: char| c == '-' || c.is_ascii_digit());
        if is_assignment(word) || is_wrappers || KEYWORDS.contains(&word.as_str()) {
            continue;
        }
        let name = basename(word);
        if !WRAPPERS.contains(&name) {
            return Some((name, &words[i + 1..]));
        }
        is_wrapped = true;
    }
    None
}

/// Whether a command surely changes no file. For one whose changes couldn't be recorded
pub fn only_reads(command: &str) -> bool {
    let Ok(reader) = Reader::read(command) else {
        return false;
    };
    let reads = |words: &[String]| match program(words) {
        Some(("git", args)) => {
            matches!(first_plain(args), Some("diff" | "log" | "show" | "status"))
        }
        Some((name, _)) => READS.contains(&name),
        None => true,
    };
    !command.contains('>') && reader.segments.iter().all(|segment| reads(&segment.words))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(command: &str) -> Option<String> {
        Check::of(command).map(|check| check.shown)
    }

    #[test]
    fn commands_that_test_or_build_are_checks() {
        for (command, name) in [
            ("cargo test", "cargo test"),
            ("cd app && cargo test 2>&1 | tail -20", "cargo test"),
            ("cargo fmt && cargo test", "cargo test"),
            ("cargo test && git add -A", "cargo test"),
            ("./verify.sh", "./verify.sh"),
            ("bash scripts/check-all.sh", "bash scripts/check-all.sh"),
            ("npm run lint:fix", "npm run lint:fix"),
            (
                "RUST_LOG=x timeout 60 cargo clippy",
                "RUST_LOG=x timeout 60 cargo clippy",
            ),
            ("python3 -m pytest -q", "python3 -m pytest -q"),
            ("python manage.py test", "python manage.py test"),
            ("npx tsc --noEmit", "npx tsc --noEmit"),
            ("go vet ./...", "go vet ./..."),
            ("make -j8", "make -j8"),
            ("bash -lc 'cargo test'", "bash -lc 'cargo test'"),
            ("(cd x; make)", "make"),
            (
                "for x in a b; do cargo test -p $x; done",
                "cargo test -p $x",
            ),
            ("docker build .", "docker build ."),
        ] {
            assert_eq!(shown(command).as_deref(), Some(name), "{command}");
        }
    }

    #[test]
    fn what_only_looks_moves_or_fetches_isnt_one() {
        for command in [
            "cat test.rs",
            "grep -r test src",
            "git commit -m 'fix the test'",
            "echo test",
            "ls build",
            "rm -rf build",
            "mkdir tests",
            "test -f x",
            "[ -f build ]",
            "cargo add test-case",
            "npm install --save-dev jest",
            "pip install pytest",
            "cargo run --example build",
            "python3 -c 'print(\"test\")'",
            "cargo test --help",
            "make clean",
            "rustfmt build.rs",
            "serve --config build/x",
            "node server.js",
            "cargo fmt",
            "echo 'cargo test",
            "bash -c 'ls test'",
            "",
        ] {
            assert_eq!(shown(command), None, "{command}");
        }
    }

    #[test]
    fn exit_code_0_counts_only_where_the_check_must_have_passed() {
        let passed = |command: &str, code| Check::of(command).unwrap().passed(Ended::Code(code));
        for command in [
            "cargo test",
            "cargo test;",
            "cd x && cargo test && echo ok",
            "cd x; cargo test",
            "cargo test 2>&1 | tail -5",
            "cargo test 2>&1 | grep -E 'test result|FAILED' | tail -3",
            "set -e; cargo test; echo done",
            "set -eo pipefail\ncargo test | head -5\necho done",
            "set -o pipefail; cargo test | head -5",
            "(cd x && cargo test)",
            "bash -c 'cargo test'",
        ] {
            assert_eq!(passed(command, 0), Some(true), "{command}");
        }
        for command in [
            "cargo test; echo $?",
            "cargo test || true",
            "false || cargo test",
            "true || cargo test && echo",
            "cargo test &",
            "cargo test | head -5",
            "cargo test | grep -q FAILED",
            "cargo test | tail -5; echo",
            "(cargo test | tail -5)",
            "(cargo test; echo)",
            "bash -c 'cargo test; echo'",
            "set -e; cargo test && ls; echo",
            "set -e; ls && cargo test; echo",
            "set -e; set +e; cargo test; echo",
            "! cargo test",
            "if cargo test; then echo; fi",
            "for x in a b; do cargo test -p $x; done",
        ] {
            assert_eq!(passed(command, 0), None, "{command}");
            let failed = passed(command, 101);
            assert_eq!(failed, Some(false), "{command}");
        }
        // grep found nothing
        assert_eq!(passed("cargo test 2>&1 | grep FAILED", 1), None);
        assert_eq!(passed("cargo test 2>&1 | tail", 1), Some(false));
        let check = Check::of("cargo test | tail").unwrap();
        assert_eq!(check.passed(Ended::Hidden), Some(false));
        assert_eq!(check.passed(Ended::Badly), Some(false));
        assert_eq!(check.passed(Ended::Task(1)), None);
    }

    #[test]
    fn a_command_that_only_reads_changed_nothing() {
        for command in [
            "ls",
            "cat a | grep b",
            "cd x && git status --short",
            "git diff",
        ] {
            assert!(only_reads(command), "{command}");
        }
        for command in [
            "cat a > b",
            "sed -i s/a/b/ x",
            "git checkout x",
            "cat a; python3 x.py",
            "echo 'a",
        ] {
            assert!(!only_reads(command), "{command}");
        }
    }
}
