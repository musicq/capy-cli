mod agent;
mod attachment;
mod cli;
mod client;
mod compact;
mod completions;
mod config_file;
mod daemon;
mod doctor;
mod exec;
mod group;
mod headless;
mod info;
mod llm;
mod mcp;
#[cfg(test)]
#[path = "../tests/shared/not_tested.rs"]
mod not_tested;
mod paths;
#[cfg(test)]
#[path = "../tests/shared/processes.rs"]
mod processes;
mod prompt;
mod proto;
mod sandbox;
mod session;
mod shell;
mod signals;
mod skills;
mod start;
mod subagent;
mod tasks;
mod thread;
mod tools;
mod ui;
mod undo;
mod update;

use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use clap::Parser;

use cli::{Cli, First, Launch};
use headless::Exit;

/// When to say that `capy -p` waits for stdin
const STDIN_HINT: Duration = Duration::from_secs(2);

fn main() -> ExitCode {
    #[cfg(unix)]
    sandbox::env::conceal();
    let code = run();
    // The first look for /undo may still go on, on its own thread. No other git starts until the process is gone
    std::mem::forget(undo::git::stop_all());
    code
}

fn run() -> ExitCode {
    // Usage errors print clap's message and exit 2; --help and --version exit 0
    let args: Vec<_> = std::env::args_os().collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(e) => {
            if let Some(problem) = cli::without_quotes(&args) {
                headless::say(problem);
                return Exit::Usage.into();
            }
            e.exit()
        }
    };
    // First, so the prompt snapshot, git detection and every tool see the new directory
    if let Some(dir) = &cli.cd
        && let Err(e) = cli::enter(dir)
    {
        headless::say(e);
        return Exit::Usage.into();
    }
    match &cli.command {
        Some(cli::Command::Update(args)) => return update::command(args),
        Some(cli::Command::Threads(args)) => {
            let registry = &*llm::REGISTRY;
            if let (Some(cli::ThreadsAction::Prune), Some(problem)) =
                (&args.action, registry.problem())
            {
                headless::say(format!(
                    "{problem}. No thread was removed: the file may say how long to keep them"
                ));
                return ExitCode::FAILURE;
            }
            return thread::command::run(args, registry.threads().keep_days);
        }
        Some(cli::Command::Completions(args)) => return completions::run(args),
        Some(cli::Command::Doctor) => return doctor::run(),
        Some(cli::Command::Daemon(args)) => return daemon::run(args),
        Some(cli::Command::Attach(args)) => {
            return tui(
                Launch::Attach(args.id.clone()),
                args.restore_ui.clone(),
                First::default(),
            );
        }
        None => {}
    }
    if cli.print {
        return print(&cli).into();
    }
    match cli.message(&args) {
        Ok(message) => {
            let first = First {
                model: cli.model.clone(),
                effort: cli.effort.clone(),
                message,
            };
            tui(cli.launch(), cli.restore_ui, first)
        }
        Err(e) => {
            headless::say(e);
            Exit::Usage.into()
        }
    }
}

fn tui(launch: Launch, restore: Option<PathBuf>, first: First) -> ExitCode {
    // Before anything is started: a cron job must not leave a background process behind
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        headless::say("the TUI needs a terminal. For scripts there is capy -p");
        return Exit::Usage.into();
    }
    // One that restarts after /update goes on: stopping would lose what is open. It shows the problem as a warning
    if restore.is_none()
        && let Some(problem) = llm::REGISTRY.problem()
    {
        headless::say(problem);
        return Exit::Usage.into();
    }
    if let Err(e) = check_choice(&launch, &first) {
        headless::say(e);
        return Exit::Usage.into();
    }
    match ui::run(launch, restore, first) {
        Ok(code) => code,
        Err(e) => {
            headless::say(e);
            ExitCode::FAILURE
        }
    }
}

/// A mistyped -m or --effort is told before anything is started. Which levels a continued thread's own model has is only
/// known once it is open
fn check_choice(launch: &Launch, first: &First) -> Result<(), String> {
    let registry = &*llm::REGISTRY;
    let model = match &first.model {
        Some(name) => registry.named(name)?,
        None if *launch == Launch::New => registry.startup(),
        None => return Ok(()),
    };
    match &first.effort {
        Some(level) => model.offers(level).map(drop),
        None => Ok(()),
    }
}

/// `capy -p`: check everything that can be checked up front (exit 2), then run headless. The run is hosted by
///
/// - the process that already has the thread, if there is one that lets others in,
/// - a new background process, with `--detach`,
/// - this process otherwise. It serves the thread's socket meanwhile, so that a TUI can watch
fn print(cli: &Cli) -> Exit {
    let usage = |e: String| {
        headless::say(e);
        Exit::Usage
    };
    let registry = &*llm::REGISTRY;
    if let Some(problem) = registry.problem() {
        return usage(problem.into());
    }
    let daemons = daemon::wanted(registry);
    let store = thread::ThreadStore::from_env(registry.threads().persist);
    if cli.detach {
        if !daemons {
            return usage(
                "--detach needs a background process, and those are off (CAPY_NO_DAEMON or `[daemon] enabled = false`)".into(),
            );
        }
        if !registry.threads().persist {
            return usage(
                "--detach needs a saved thread, or nobody could see the result (`[threads] persist = false`)".into(),
            );
        }
    }
    let id = match headless_id(store.as_ref(), cli) {
        Ok(id) => id,
        Err(exit) => return exit,
    };
    let choose = |default| {
        cli::choose_model_from(
            registry,
            default,
            cli.model.as_deref(),
            cli.effort.as_deref(),
        )
    };
    let choose_startup = || {
        registry.check_startup(cli.model.as_deref(), cli.effort.as_deref())?;
        choose((registry.startup(), registry.startup_effort()))
    };
    // A new thread's flags can be checked before anything is started
    let new = match id {
        Some(_) => None,
        None => match choose_startup() {
            Ok((model, effort)) => Some(headless_options(cli, model, effort)),
            Err(e) => return usage(e),
        },
    };
    let stdin = io::stdin();
    // Until its end is read, a signal just ends the process
    let hint = (!stdin.is_terminal() && cli::adds_stdin(cli.prompt.as_deref())).then(waiting_hint);
    let prompt = match cli::read_prompt(
        cli.prompt.as_deref(),
        stdin.is_terminal(),
        &mut stdin.lock(),
    ) {
        Ok(prompt) => prompt,
        Err(e) => return usage(e),
    };
    drop(hint);
    if let Some(new) = &new
        && let Some(exit) = headless::check_key(new, None, cli.detach)
    {
        return exit;
    }

    let start = cli.detach || (daemons && daemon::wanted_for_print());
    if start && store.is_none() {
        return usage("no capy home for the background process (set HOME or CAPY_HOME)".into());
    }
    if let Err(e) = signals::watch(|| {}) {
        headless::say(format!("couldn't watch for signals: {e}"));
        return Exit::Failed;
    }
    let elsewhere = headless::Remote {
        start,
        detach: cli.detach,
    };
    let resume = loop {
        if let Some(store) = store
            .as_ref()
            .filter(|_| start || (daemons && id.is_some()))
        {
            // The thread's own model and effort, unless -m or --effort say otherwise
            let done = headless::run_remote(store, id, &prompt, elsewhere, |name, effort| {
                let choice = match registry.find(name) {
                    Some(model) => choose((model, offered(model, effort))),
                    None => choose_startup(),
                };
                choice.map(|(model, effort)| headless_options(cli, model, effort))
            });
            if let Some(exit) = done {
                return exit;
            }
        }
        let (Some(id), Some(store)) = (id, &store) else {
            break None;
        };
        match session::open(store, id) {
            Ok(resume) => break Some(resume),
            // Another capy took the thread just now: join that one. If it doesn't let anyone in, that is an error above
            Err(thread::Error::Locked(_)) if daemons => {}
            Err(e) => {
                headless::say(e);
                return Exit::Failed;
            }
        }
    };
    // A continued thread keeps its model and effort unless -m or --effort say otherwise
    let own = resume.as_ref().and_then(|resume| {
        let name = resume.model()?;
        let model = registry.find(name);
        if model.is_none() {
            headless::say(format!(
                "warning: thread {} used `{name}`, which is not configured any more; using `{}`",
                resume.id().short(),
                cli.model.as_deref().unwrap_or(&registry.startup().name())
            ));
        }
        model.map(|model| (model, offered(model, resume.effort())))
    });
    let (model, effort) = match own.map_or_else(choose_startup, choose) {
        Ok(choice) => choice,
        Err(e) => return usage(e),
    };
    let options = headless_options(cli, model, effort);
    if let Some(resume) = &resume
        && let Some(exit) = headless::check_key(&options, Some(resume.id()), false)
    {
        return exit;
    }
    let thread = headless::Thread {
        store,
        resume,
        // Nobody could find an unsaved one
        serve: daemons && registry.threads().persist,
    };
    headless::run(options, thread, prompt, registry.warning.as_deref())
}

/// Say what capy waits for when stdin is still open after a while. Not when what this returns is dropped before: a pipe
/// that nobody closes looks like a run that hangs
fn waiting_hint() -> mpsc::Sender<()> {
    let (ended, waiting) = mpsc::channel();
    std::thread::spawn(move || {
        if waiting.recv_timeout(STDIN_HINT) == Err(mpsc::RecvTimeoutError::Timeout) {
            headless::say("waiting for stdin to end; without input for the prompt use < /dev/null");
        }
    });
    ended
}

/// The model's own copy of an effort level, if it has that level
fn offered(model: &llm::Model, effort: Option<&str>) -> Option<&'static str> {
    effort.and_then(|effort| model.offers(effort).ok())
}

fn headless_options(
    cli: &Cli,
    model: &'static llm::Model,
    effort: Option<&'static str>,
) -> headless::Options {
    headless::Options {
        model,
        effort,
        format: cli.output_format,
        allow_risky: cli.allow_risky,
        max_turns: cli.max_turns,
        verbose: cli.verbose,
        open: headless::openings(&cli.allow, &cli.allow_write),
        no_sandbox: cli.no_sandbox,
    }
}

/// Which thread `-c` or `--resume ID` names. None: a new one
fn headless_id(
    store: Option<&thread::ThreadStore>,
    cli: &Cli,
) -> Result<Option<thread::ThreadId>, Exit> {
    let usage = |e: String| {
        headless::say(e);
        Exit::Usage
    };
    let wanted = match cli.launch() {
        Launch::New => return Ok(None),
        Launch::Pick => return Err(usage("--resume needs a thread id with -p".into())),
        Launch::Continue => None,
        Launch::Resume(id) | Launch::Attach(id) => Some(id),
    };
    let Some(store) = store else {
        return Err(usage(
            "no capy home to keep threads in (set HOME or CAPY_HOME)".into(),
        ));
    };
    let cwd = std::env::current_dir()
        .map_err(|e| usage(format!("can't read the working directory: {e}")))?;
    let project = prompt::project_dir(&cwd);
    match thread::pick(store, &project, wanted.as_deref()) {
        Ok(Some(id)) => Ok(Some(id)),
        Ok(None) => {
            headless::say("no earlier thread in this project; starting a new one");
            Ok(None)
        }
        Err(e @ (thread::Error::NotFound(_) | thread::Error::Ambiguous(..))) => {
            Err(usage(e.to_string()))
        }
        Err(e) => {
            headless::say(e);
            Err(Exit::Failed)
        }
    }
}
