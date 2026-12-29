//! The command line. `capy` alone opens the TUI, `capy "fix the failing test"` opens it and sends that; `capy -p` runs
//! one task headless (see headless.rs).
//!
//! Parsing is clap's derive API: the struct below is the whole interface, and clap generates `--help`,
//! `--version` and the usage errors (exit code 2) from it. The flags that only make sense for a headless run
//! `requires = "print"`, so `capy --verbose` without `-p` is a usage error instead of being silently ignored.
//! The rest of this file turns the raw strings into checked values; it takes the registry and stdin as
//! arguments so tests can drive it without a config file or a real terminal

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum, ValueHint};

use crate::config_file;
use crate::llm::{Model, Registry};

#[derive(Parser, Debug)]
#[command(
    name = "capy",
    version = crate::proto::VERSION,
    about = "A coding agent in your terminal",
    after_help = "Without -p, capy opens the interactive TUI.",
    // `capy -p update` is a prompt, not the subcommand
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Run one task without the TUI, print the result and exit
    #[arg(short = 'p', long = "print")]
    pub print: bool,

    /// What to do, in quotes. The TUI opens and sends it; one word alone needs `--` before it, but not with
    /// -c or -r. With -p it is the task:
    /// omit it or pass `-` to read it from stdin. When stdin is piped and a prompt is given too, stdin is appended to
    /// the prompt
    #[arg(value_name = "PROMPT")]
    pub prompt: Option<String>,

    /// Model for this run or this thread, e.g. anthropic/claude-opus-5-5 (not saved to the config)
    #[arg(short = 'm', long, value_name = "PROVIDER/ID")]
    pub model: Option<String>,

    /// Thinking effort for this run or this thread; must be a level the model offers
    #[arg(long, value_name = "LEVEL")]
    pub effort: Option<String>,

    /// What -p prints on stdout
    #[arg(
        long,
        value_enum,
        value_name = "FORMAT",
        default_value_t = OutputFormat::Text,
        requires = "print"
    )]
    pub output_format: OutputFormat,

    /// Change to DIR before anything else; it becomes the working directory and project
    #[arg(short = 'C', long = "cd", value_name = "DIR", value_hint = ValueHint::DirPath)]
    pub cd: Option<PathBuf>,

    /// Run actions that would ask for approval in the TUI (by default -p denies them)
    #[arg(long, requires = "print")]
    pub allow_risky: bool,

    /// Open something for this run: a path for reading, $NAME (a variable that is hidden from commands), or one of
    /// ssh, gpg, keychain, gh, docker, clipboard, apps. Can be repeated
    #[arg(long, value_name = "WHAT", requires = "print")]
    pub allow: Vec<String>,

    /// Open a path for reading and writing for this run. Can be repeated
    #[arg(long, value_name = "PATH", requires = "print")]
    pub allow_write: Vec<String>,

    /// Let commands and file tools reach all your files in this run
    #[arg(long, requires = "print")]
    pub no_sandbox: bool,

    /// Stop with an error after N model requests
    #[arg(long, value_name = "N", requires = "print", value_parser = clap::value_parser!(u32).range(1..))]
    pub max_turns: Option<u32>,

    /// With -p in text mode, report tool calls and approvals on stderr as they happen
    #[arg(long, requires = "print")]
    pub verbose: bool,

    /// With -p, run the task in the background: print the thread's id and exit once it has started. Follow it with
    /// `capy attach ID`
    #[arg(long, requires = "print")]
    pub detach: bool,

    /// Continue the most recent thread of this project (a new one if it has none)
    #[arg(short = 'c', long = "continue", conflicts_with = "resume")]
    pub continue_thread: bool,

    /// Open the thread with this id (a unique prefix is enough). Without an id the TUI shows the threads to choose from
    #[arg(
        short = 'r',
        long,
        value_name = "ID",
        num_args = 0..=1,
        default_missing_value = ""
    )]
    pub resume: Option<String>,

    /// The state file of the capy that restarted into this one after `/update` (see ui/restart.rs)
    #[arg(long, value_name = "FILE", hide = true, conflicts_with = "print")]
    pub restore_ui: Option<PathBuf>,
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Install the newest capy release, or check for one, or go back to the previous version
    Update(crate::update::UpdateArgs),
    /// Open a thread by its id, from any directory, also while it is running
    Attach(AttachArgs),
    /// List this project's threads, newest first; stop, remove or prune them
    Threads(ThreadsArgs),
    /// Check what capy needs, for when something doesn't work and for bug reports. No keys, nothing of your threads
    Doctor,
    /// Print the script that lets your shell complete capy's commands and flags
    Completions(crate::completions::CompletionsArgs),
    /// Host one thread in the background (started by capy itself, see daemon/mod.rs)
    #[command(hide = true)]
    Daemon(crate::daemon::DaemonArgs),
}

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct AttachArgs {
    /// The thread's id or a unique prefix of it
    pub id: String,
    /// The state file of the capy that restarted into this one after `/update` (see ui/restart.rs)
    #[arg(long, value_name = "FILE", hide = true)]
    pub restore_ui: Option<PathBuf>,
}

#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadsArgs {
    #[command(subcommand)]
    pub action: Option<ThreadsAction>,
    /// Every project's threads, not just this one's
    #[arg(long)]
    pub all: bool,
    /// One JSON array instead of the table
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum ThreadsAction {
    /// End the process a thread runs in. A reply in progress is cancelled; the thread stays and can be resumed
    Stop {
        /// The thread's id or a unique prefix of it
        id: String,
        /// Kill the process if it doesn't answer
        #[arg(long)]
        force: bool,
    },
    /// Delete a thread (refused while a capy process has it open)
    Rm {
        /// The thread's id or a unique prefix of it
        id: String,
    },
    /// Delete threads with no activity for `[threads] keep_days` days (threads in use are kept)
    Prune,
}

/// What the TUI does as soon as its thread is there
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct First {
    /// `-m` and `--effort`: a switch as with /model, but not saved
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Sent as if it had been typed
    pub message: Option<String>,
}

/// Which thread the TUI opens with
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// A new thread (`capy`)
    New,
    /// The most recent thread of the project (`-c`)
    Continue,
    /// This thread (`-r ID`)
    Resume(String),
    /// A new thread with the `/resume` page open (`-r` alone)
    Pick,
    /// This thread, in its own directory (`capy attach ID`)
    Attach(String),
}

impl Cli {
    pub fn launch(&self) -> Launch {
        match self.resume.as_deref() {
            Some("") => Launch::Pick,
            Some(_) if self.behind_resume().is_some() => Launch::Pick,
            Some(id) => Launch::Resume(id.to_string()),
            None if self.continue_thread => Launch::Continue,
            None => Launch::New,
        }
    }

    /// `capy -r "fix the test"`: clap takes the message for the id, but no id has a space
    fn behind_resume(&self) -> Option<&str> {
        let text = self.resume.as_deref()?;
        let message = !self.print && self.prompt.is_none() && text.trim().contains(' ');
        message.then_some(text)
    }

    /// The message that the TUI sends when it opens. `args`: the command line, which says whether there was a `--`.
    ///
    /// One word is more likely a mistyped command, and sending that would cost money. A sentence in Chinese or Japanese
    /// has no spaces, and no command is written like that. Nor can a command follow `-c` or `-r`: `capy -c continue`
    pub fn message(&self, args: &[OsString]) -> Result<Option<String>, String> {
        let Some(text) = self.behind_resume().or(self.prompt.as_deref()) else {
            return Ok(None);
        };
        let word = text.trim();
        if word.is_empty() {
            return Err("empty prompt".into());
        }
        // Behind `--` there is only the message
        let meant = args.iter().rev().nth(1).is_some_and(|arg| arg == "--");
        // The first argument is where a command stands
        let first = args.get(1).is_some_and(|arg| arg == text);
        let behind_flag = (self.continue_thread || self.resume.is_some()) && !first;
        if meant || behind_flag || !word.is_ascii() || word.contains(char::is_whitespace) {
            return Ok(Some(text.to_string()));
        }
        let cli = Self::command();
        let commands = cli.get_subcommands().filter(|c| !c.is_hide_set());
        let hint = match config_file::nearest(word, commands.map(|c| c.get_name())) {
            Some(command) => format!(" Did you mean \"capy {command}\"?"),
            None => String::new(),
        };
        // The other arguments may need quotes: name only the part that changes
        let send = match args.len() {
            2 => format!("capy -- {word}"),
            _ => format!("-- {word} (at the end)"),
        };
        Err(format!(
            "no command \"{word}\".{hint} To send it as a message: {send}"
        ))
    }
}

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputFormat {
    /// Only the final assistant text
    Text,
    /// One JSON object when the run ends
    Json,
    /// One JSON event per line as things happen, ending with the result object
    StreamJson,
}

/// What to say about a command line that clap refuses because the message in it has no quotes: `capy fix the test`. clap
/// takes the second word for a subcommand and says that
pub fn without_quotes(args: &[OsString]) -> Option<String> {
    let args: Option<Vec<&str>> = args.iter().skip(1).map(|arg| arg.to_str()).collect();
    let args = args?;
    let flags = args.iter().take_while(|arg| matches!(**arg, "-p" | "-c"));
    let (flags, words) = args.split_at(flags.count());
    let is_command = |word: &&str| Cli::command().find_subcommand(word).is_some();
    let message = words.len() > 1 && !words.iter().any(|word| word.starts_with('-'));
    if !message || words.first().is_some_and(is_command) {
        return None;
    }
    let flags: String = flags.iter().map(|flag| format!("{flag} ")).collect();
    let words = words.join(" ");
    Some(format!("a message needs quotes: capy {flags}\"{words}\""))
}

/// Change into `-C <dir>`. Must run before anything reads the working directory (the prompt snapshot, git, tools)
pub fn enter(dir: &Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("--cd: not a directory: {}", dir.display()));
    }
    std::env::set_current_dir(dir).map_err(|e| format!("--cd {}: {e}", dir.display()))
}

/// Whether stdin is only an addition: PROMPT has the task
pub fn adds_stdin(arg: Option<&str>) -> bool {
    arg.is_some_and(|arg| arg != "-" && !arg.trim().is_empty())
}

/// Work out the task text from the PROMPT argument and stdin.
///
/// - no PROMPT or `-`: the whole of stdin is the prompt (refused when stdin is a terminal: nobody would know to type)
/// - PROMPT with stdin piped: stdin is appended inside a `<stdin>` block, like `cat log | capy -p "explain"`
/// - PROMPT with stdin a terminal: just PROMPT
///
/// Blank results are usage errors. Invalid UTF-8 on stdin is replaced rather than refused: logs often have some
pub fn read_prompt(
    arg: Option<&str>,
    stdin_is_terminal: bool,
    stdin: &mut dyn Read,
) -> Result<String, String> {
    let read = |stdin: &mut dyn Read| -> Result<String, String> {
        let mut bytes = Vec::new();
        stdin
            .read_to_end(&mut bytes)
            .map_err(|e| format!("couldn't read stdin: {e}"))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    let prompt = match arg {
        None | Some("-") => {
            if stdin_is_terminal {
                return Err("no prompt: pass one after -p or pipe it on stdin".into());
            }
            read(stdin)?.trim().to_string()
        }
        Some(arg) => {
            let piped = if stdin_is_terminal {
                String::new()
            } else {
                read(stdin)?
            };
            let (arg, piped) = (arg.trim(), piped.trim_end());
            match (arg.is_empty(), piped.trim().is_empty()) {
                (_, true) => arg.to_string(),
                (true, false) => piped.to_string(),
                (false, false) => format!("{arg}\n\n<stdin>\n{piped}\n</stdin>"),
            }
        }
    };
    if prompt.is_empty() {
        return Err("empty prompt".into());
    }
    Ok(prompt)
}

#[cfg(test)]
/// Pick the model and effort for a headless run. Without `-m` it's the startup model from the config; without
/// `--effort`, the config's effort when that's the model in use, else the model's own default
pub fn choose_model(
    registry: &'static Registry,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(&'static Model, Option<&'static str>), String> {
    let default = (registry.startup(), registry.startup_effort());
    choose_model_from(registry, default, model, effort)
}

/// The same with another default than the config's: a continued thread's model and effort
pub fn choose_model_from(
    registry: &'static Registry,
    (startup, startup_effort): (&'static Model, Option<&'static str>),
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(&'static Model, Option<&'static str>), String> {
    let model = match model {
        None => startup,
        Some(name) => registry.named(name)?,
    };
    let effort = match effort {
        Some(level) => Some(model.offers(level)?),
        None if std::ptr::eq(model, startup) => startup_effort.or(model.effort),
        None => model.effort,
    };
    Ok((model, effort))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("capy").chain(args.iter().copied()))
    }

    fn registry() -> &'static Registry {
        // 'static like the real REGISTRY; leaking one small table per test is fine
        Box::leak(Box::new(Registry::load(None)))
    }

    #[test]
    fn no_arguments_is_the_tui() {
        let cli = parse(&[]).unwrap();
        assert!(!cli.print);
        assert!(cli.prompt.is_none());
        assert_eq!(cli.output_format, OutputFormat::Text);
    }

    /// Older versions restart into this one with exactly these arguments: they can't change
    #[test]
    fn the_restart_after_an_update_parses() {
        let cli = parse(&["-r", "0193a5b2-7c3d", "--restore-ui", "/h/run/ui-7.json"]).unwrap();
        assert_eq!(cli.launch(), Launch::Resume("0193a5b2-7c3d".into()));
        assert_eq!(cli.restore_ui, Some(PathBuf::from("/h/run/ui-7.json")));
        let cli = parse(&["--restore-ui", "/h/run/ui-7.json"]).unwrap();
        assert_eq!(cli.launch(), Launch::New);
        assert!(parse(&["-p", "x", "--restore-ui", "f"]).is_err());
        let help = <Cli as clap::CommandFactory>::command().render_long_help();
        assert!(!help.to_string().contains("restore-ui"));
        // Since phase 3
        let cli = parse(&[
            "attach",
            "0193a5b2-7c3d",
            "--restore-ui",
            "/h/run/ui-7.json",
        ])
        .unwrap();
        let expected = AttachArgs {
            id: "0193a5b2-7c3d".into(),
            restore_ui: Some(PathBuf::from("/h/run/ui-7.json")),
        };
        assert_eq!(cli.command, Some(Command::Attach(expected)));
    }

    #[test]
    fn attach_stop_and_detach() {
        assert!(parse(&["attach"]).is_err());
        let cli = parse(&["threads", "stop", "0193", "--force"]).unwrap();
        let Some(Command::Threads(args)) = cli.command else {
            panic!("not threads");
        };
        let stop = ThreadsAction::Stop {
            id: "0193".into(),
            force: true,
        };
        assert_eq!(args.action, Some(stop));
        assert!(parse(&["-p", "x", "--detach"]).unwrap().detach);
        // It means nothing to the TUI
        assert!(parse(&["--detach"]).is_err());
    }

    #[test]
    fn every_flag_parses() {
        let cli = parse(&[
            "-C",
            "/tmp",
            "-p",
            "fix it",
            "-m",
            "anthropic/claude-opus-5-5",
            "--effort",
            "max",
            "--output-format",
            "stream-json",
            "--allow-risky",
            "--max-turns",
            "3",
            "--verbose",
        ])
        .unwrap();
        assert!(cli.print);
        assert_eq!(cli.prompt.as_deref(), Some("fix it"));
        assert_eq!(cli.model.as_deref(), Some("anthropic/claude-opus-5-5"));
        assert_eq!(cli.effort.as_deref(), Some("max"));
        assert_eq!(cli.output_format, OutputFormat::StreamJson);
        assert_eq!(cli.cd.as_deref(), Some(Path::new("/tmp")));
        assert!(cli.allow_risky);
        assert_eq!(cli.max_turns, Some(3));
        assert!(cli.verbose);

        let cli = parse(&[
            "--print",
            "--model=deepseek/deepseek-flash",
            "--output-format=json",
        ])
        .unwrap();
        assert!(cli.print && cli.prompt.is_none());
        assert_eq!(cli.output_format, OutputFormat::Json);
        // The prompt can come after the flags, and `-` is a prompt (stdin), not a flag
        assert_eq!(
            parse(&["-p", "--verbose", "-"]).unwrap().prompt.as_deref(),
            Some("-")
        );
        // -C alone is fine for the TUI
        assert!(!parse(&["--cd", "/tmp"]).unwrap().print);
    }

    #[test]
    fn headless_flags_need_print_and_bad_values_are_usage_errors() {
        for args in [
            &["--output-format", "json"][..],
            &["--allow-risky"],
            &["--allow", "ssh"],
            &["--allow-write", "/tmp/x"],
            &["--no-sandbox"],
            &["--max-turns", "2"],
            &["--verbose"],
        ] {
            let error = parse(args).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument, "{args:?}");
            assert_eq!(error.exit_code(), 2);
        }
        for args in [
            &["-p", "--output-format", "yaml"][..],
            &["-p", "--max-turns", "0"],
            &["-p", "--max-turns", "lots"],
            &["--nope"],
        ] {
            assert_eq!(parse(args).unwrap_err().exit_code(), 2, "{args:?}");
        }
    }

    #[test]
    fn update_subcommand() {
        use crate::update::UpdateArgs;
        let update = |args: &[&str]| match parse(args).unwrap().command {
            Some(Command::Update(update)) => update,
            other => panic!("no update subcommand in {args:?}: {other:?}"),
        };
        assert_eq!(update(&["update"]), UpdateArgs::default());
        assert!(update(&["update", "--check"]).check);
        assert!(update(&["update", "--rollback"]).rollback);
        assert!(update(&["update", "--status"]).status);
        assert!(update(&["update", "--install-self"]).install_self);
        // One at a time
        let error = parse(&["update", "--check", "--rollback"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
        // After -p, `update` is the prompt
        let cli = parse(&["-p", "update"]).unwrap();
        assert!(cli.print && cli.command.is_none());
        assert_eq!(cli.prompt.as_deref(), Some("update"));
        assert!(parse(&["-p", "update the docs"]).unwrap().command.is_none());
        assert!(parse(&[]).unwrap().command.is_none());
    }

    #[test]
    fn continue_resume_and_threads_parse() {
        assert_eq!(parse(&[]).unwrap().launch(), Launch::New);
        for args in [&["-c"][..], &["--continue"]] {
            assert_eq!(parse(args).unwrap().launch(), Launch::Continue);
        }
        assert_eq!(parse(&["-r"]).unwrap().launch(), Launch::Pick);
        assert_eq!(parse(&["--resume"]).unwrap().launch(), Launch::Pick);
        assert_eq!(
            parse(&["-r", "0193a5b2"]).unwrap().launch(),
            Launch::Resume("0193a5b2".into())
        );
        assert_eq!(
            parse(&["--resume=0193"]).unwrap().launch(),
            Launch::Resume("0193".into())
        );
        // -c and -r can't be combined
        let error = parse(&["-c", "-r", "0193"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ArgumentConflict);

        // Headless: the prompt and the thread
        let cli = parse(&["-p", "go on", "-c"]).unwrap();
        assert!(cli.print && cli.continue_thread);
        assert_eq!(cli.prompt.as_deref(), Some("go on"));
        let cli = parse(&["-p", "go on", "--resume", "0193a5b2"]).unwrap();
        assert_eq!(cli.resume.as_deref(), Some("0193a5b2"));
        assert_eq!(cli.prompt.as_deref(), Some("go on"));
        let cli = parse(&["-p", "-r", "0193", "go on"]).unwrap();
        assert_eq!(cli.resume.as_deref(), Some("0193"));
        assert_eq!(cli.prompt.as_deref(), Some("go on"));

        let threads = |args: &[&str]| match parse(args).unwrap().command {
            Some(Command::Threads(threads)) => threads,
            other => panic!("{args:?}: {other:?}"),
        };
        assert_eq!(threads(&["threads"]), ThreadsArgs::default());
        let all = threads(&["threads", "--all", "--json"]);
        assert!(all.all && all.json && all.action.is_none());
        assert_eq!(
            threads(&["threads", "rm", "0193"]).action,
            Some(ThreadsAction::Rm { id: "0193".into() })
        );
        assert_eq!(
            threads(&["threads", "prune"]).action,
            Some(ThreadsAction::Prune)
        );
        assert_eq!(
            parse(&["threads", "rm"]).unwrap_err().kind(),
            ErrorKind::MissingRequiredArgument
        );
        assert!(parse(&["threads", "stop"]).is_err());
        // After -p, `threads` is the prompt
        let cli = parse(&["-p", "threads"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.prompt.as_deref(), Some("threads"));
    }

    fn message(args: &[&str]) -> Result<Option<String>, String> {
        let line: Vec<OsString> = ["capy"].iter().chain(args).map(OsString::from).collect();
        parse(args).unwrap().message(&line)
    }

    #[test]
    fn a_message_for_the_tui() {
        let sent = |args: &[&str]| message(args).unwrap();
        assert_eq!(sent(&[]), None);
        assert_eq!(sent(&["-r", "0193"]), None);
        let fix = Some("fix the test".to_string());
        for (args, launch) in [
            (&["fix the test"][..], Launch::New),
            (&["-C", "/tmp", "fix the test"], Launch::New),
            (&["-c", "fix the test"], Launch::Continue),
            (&["fix the test", "-c"], Launch::Continue),
            (
                &["-r", "0193", "fix the test"],
                Launch::Resume("0193".into()),
            ),
            (&["fix the test", "-r"], Launch::Pick),
            // clap takes this for the id
            (&["-r", "fix the test"], Launch::Pick),
        ] {
            assert_eq!(sent(args), fix, "{args:?}");
            assert_eq!(parse(args).unwrap().launch(), launch, "{args:?}");
        }
        let cli = parse(&["-m", "a/b", "--effort", "low"]).unwrap();
        assert_eq!((cli.model.as_deref(), cli.print), (Some("a/b"), false));
        // With -p it stays what it was
        let cli = parse(&["-p", "-r", "fix the test"]).unwrap();
        assert_eq!(cli.launch(), Launch::Resume("fix the test".into()));
        assert_eq!(message(&["  "]).unwrap_err(), "empty prompt");
    }

    #[test]
    fn one_word_is_a_mistyped_command() {
        assert_eq!(
            message(&["thread"]).unwrap_err(),
            "no command \"thread\". Did you mean \"capy threads\"? To send it as a message: capy -- thread"
        );
        assert_eq!(
            message(&["hello"]).unwrap_err(),
            "no command \"hello\". To send it as a message: capy -- hello"
        );
        // Hidden, so no hint
        assert!(!message(&["daemons"]).unwrap_err().contains("Did you mean"));
        assert_eq!(
            message(&["-C", "/tmp", "thread"]).unwrap_err(),
            "no command \"thread\". Did you mean \"capy threads\"? To send it as a message: -- thread (at the end)"
        );
        // The word stands where a command stands
        assert!(message(&["thread", "-c"]).is_err());
        for args in [&["--", "thread"][..], &["-c", "--", "thread"]] {
            assert_eq!(message(args).unwrap().as_deref(), Some("thread"));
        }
        // No command can follow these
        for args in [&["-c", "continue"][..], &["-r", "0193", "continue"]] {
            assert_eq!(message(args).unwrap().as_deref(), Some("continue"));
        }
        // No command looks like this, and there is nowhere to put a space
        let chinese = message(&["修复失败的测试"]).unwrap();
        assert_eq!(chinese.as_deref(), Some("修复失败的测试"));
    }

    #[test]
    fn a_message_without_quotes_is_told_from_other_mistakes() {
        let said = |args: &[&str]| {
            assert!(parse(args).is_err(), "{args:?}");
            let line: Vec<OsString> = ["capy"].iter().chain(args).map(OsString::from).collect();
            without_quotes(&line)
        };
        let quotes = |line: &str| Some(format!("a message needs quotes: capy {line}"));
        assert_eq!(said(&["fix", "the", "test"]), quotes("\"fix the test\""));
        let expected = quotes("-p \"fix the test\"");
        assert_eq!(said(&["-p", "fix", "the", "test"]), expected);
        assert_eq!(said(&["threads", "remove"]), None);
        assert_eq!(said(&["--nope"]), None);
        assert_eq!(said(&["fix", "--nope"]), None);
    }

    #[test]
    fn help_and_version_exit_zero() {
        for (args, kind) in [
            (&["--help"][..], ErrorKind::DisplayHelp),
            (&["-h"], ErrorKind::DisplayHelp),
            (&["--version"], ErrorKind::DisplayVersion),
            (&["-V"], ErrorKind::DisplayVersion),
        ] {
            let error = parse(args).unwrap_err();
            assert_eq!(error.kind(), kind);
            assert_eq!(error.exit_code(), 0);
        }
    }

    #[test]
    fn prompt_from_argument_stdin_or_both() {
        let read = |arg, terminal, input: &str| read_prompt(arg, terminal, &mut input.as_bytes());
        // Argument with a terminal: stdin isn't touched
        assert_eq!(read(Some("hi"), true, "ignored").unwrap(), "hi");
        // Argument with nothing piped (e.g. < /dev/null)
        assert_eq!(read(Some(" hi \n"), false, "").unwrap(), "hi");
        // Only stdin
        assert_eq!(read(None, false, "  task\n").unwrap(), "task");
        assert_eq!(read(Some("-"), false, "task").unwrap(), "task");
        // Both: stdin goes after the prompt in its own block, its indentation kept
        assert_eq!(
            read(Some("explain"), false, "  line 1\nline 2\n").unwrap(),
            "explain\n\n<stdin>\n  line 1\nline 2\n</stdin>"
        );
        // A blank argument with piped stdin uses stdin
        assert_eq!(read(Some(""), false, "task").unwrap(), "task");
    }

    #[test]
    fn missing_or_empty_prompts_are_refused() {
        let read = |arg, terminal, input: &str| read_prompt(arg, terminal, &mut input.as_bytes());
        assert!(read(None, true, "").unwrap_err().contains("no prompt"));
        assert!(read(Some("-"), true, "").unwrap_err().contains("no prompt"));
        assert_eq!(read(None, false, " \n\t").unwrap_err(), "empty prompt");
        assert_eq!(read(Some("  "), true, "").unwrap_err(), "empty prompt");
        assert_eq!(read(Some(""), false, "\n").unwrap_err(), "empty prompt");
    }

    #[test]
    fn invalid_utf8_on_stdin_is_replaced() {
        let mut input: &[u8] = b"bad \xff byte";
        assert_eq!(
            read_prompt(None, false, &mut input).unwrap(),
            "bad \u{fffd} byte"
        );
    }

    #[test]
    fn model_and_effort_are_checked() {
        let registry = registry();
        // Defaults: the startup model at its default effort
        let (model, effort) = choose_model(registry, None, None).unwrap();
        assert_eq!(model.name(), crate::llm::DEFAULT_MODEL);
        assert_eq!(effort, model.effort);

        let (model, effort) =
            choose_model(registry, Some("anthropic/claude-haiku-5-5"), None).unwrap();
        assert_eq!(model.id, "claude-haiku-5-5");
        assert_eq!(effort, Some("medium"));

        let (model, effort) =
            choose_model(registry, Some("anthropic/claude-opus-5-5"), Some("max")).unwrap();
        assert_eq!(model.id, "claude-opus-5-5");
        assert_eq!(effort, Some("max"));

        let error = choose_model(registry, Some("nope/model"), None)
            .err()
            .unwrap();
        assert!(error.starts_with("unknown model `nope/model`; valid models: "));
        assert!(error.contains("deepseek/deepseek-flash"));
        assert!(error.contains("anthropic/claude-opus-5-5"));

        let error = choose_model(registry, None, Some("xhigh")).err().unwrap();
        assert_eq!(
            error,
            "deepseek/deepseek-flash has no effort `xhigh`; it offers none, low, high, max"
        );
    }

    #[test]
    fn the_configured_effort_only_applies_to_the_configured_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "model = 'deepseek/deepseek-flash'\neffort = 'low'\n").unwrap();
        let registry: &'static Registry = Box::leak(Box::new(Registry::load(Some(&path))));
        assert_eq!(choose_model(registry, None, None).unwrap().1, Some("low"));
        let named = Some("deepseek/deepseek-flash");
        assert_eq!(choose_model(registry, named, None).unwrap().1, Some("low"));
        let other = Some("deepseek/deepseek-v4-pro");
        assert_eq!(choose_model(registry, other, None).unwrap().1, Some("high"));
        assert_eq!(
            choose_model(registry, None, Some("none")).unwrap().1,
            Some("none")
        );
    }

    #[test]
    fn cd_must_be_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, "").unwrap();
        assert!(enter(&file).unwrap_err().contains("not a directory"));
        assert!(
            enter(&dir.path().join("missing"))
                .unwrap_err()
                .contains("not a directory")
        );
    }
}
