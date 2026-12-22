mod agent;
mod attachment;
mod cli;
mod client;
mod daemon;
mod exec;
mod headless;
mod llm;
mod mcp;
mod paths;
mod prompt;
mod proto;
mod session;
mod skills;
mod thread;
mod tools;
mod ui;
mod update;

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use clap::Parser;

use cli::{Cli, Launch};
use headless::Exit;

fn main() -> ExitCode {
    // Usage errors print clap's message and exit 2; --help and --version exit 0
    let cli = Cli::parse();
    // First, so the prompt snapshot, git detection and every tool see the new directory
    if let Some(dir) = &cli.cd
        && let Err(e) = cli::enter(dir)
    {
        eprintln!("capy: {e}");
        return Exit::Usage.into();
    }
    match &cli.command {
        Some(cli::Command::Update(args)) => return update::command(args),
        Some(cli::Command::Threads(args)) => {
            return thread::command::run(args, llm::REGISTRY.threads().keep_days);
        }
        Some(cli::Command::Daemon(args)) => return daemon::run(args),
        None => {}
    }
    if cli.print {
        if daemon::enabled() {
            return print_in_daemon(&cli).into();
        }
        return print(cli).into();
    }
    match ui::run(cli.launch(), cli.restore_ui) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("capy: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `capy -p`: check everything that can be checked up front (exit 2), then run headless
fn print(cli: Cli) -> Exit {
    let usage = |e: String| {
        eprintln!("capy: {e}");
        Exit::Usage
    };
    let registry = &*llm::REGISTRY;
    let thread = match headless_thread(registry, &cli) {
        Ok(thread) => thread,
        Err(exit) => return exit,
    };
    // A continued thread keeps its model and effort unless -m or --effort say otherwise
    let mut default = (registry.startup(), registry.startup_effort());
    if let Some(resume) = &thread.resume
        && let Some(name) = resume.model()
    {
        match registry.find(name) {
            Some(model) => {
                let effort = resume
                    .effort()
                    .and_then(|effort| model.efforts.iter().copied().find(|&l| l == effort));
                default = (model, effort);
            }
            None => eprintln!(
                "capy: warning: thread {} used `{name}`, which is not configured any more; using `{}`",
                resume.id().short(),
                default.0.name()
            ),
        }
    }
    let (model, effort) = match cli::choose_model_from(
        registry,
        default,
        cli.model.as_deref(),
        cli.effort.as_deref(),
    ) {
        Ok(choice) => choice,
        Err(e) => return usage(e),
    };
    let stdin = io::stdin();
    let prompt = match cli::read_prompt(
        cli.prompt.as_deref(),
        stdin.is_terminal(),
        &mut stdin.lock(),
    ) {
        Ok(prompt) => prompt,
        Err(e) => return usage(e),
    };
    let options = headless_options(&cli, model, effort);
    headless::run(options, thread, prompt, registry.warning.as_deref())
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
    }
}

/// `capy -p` with CAPY_DAEMON=1: the thread runs in its daemon, one that is there already or a new one that exits
/// after the run. A continued thread is not opened here: its daemon owns it
fn print_in_daemon(cli: &Cli) -> Exit {
    let usage = |e: String| {
        eprintln!("capy: {e}");
        Exit::Usage
    };
    let registry = &*llm::REGISTRY;
    let store = thread::ThreadStore::from_env(registry.threads().persist);
    let id = match headless_id(store.as_ref(), cli) {
        Ok(id) => id,
        Err(exit) => return exit,
    };
    let Some(store) = store else {
        return usage("no capy home for the background process (set HOME or CAPY_HOME)".into());
    };
    let choose = |default| {
        cli::choose_model_from(
            registry,
            default,
            cli.model.as_deref(),
            cli.effort.as_deref(),
        )
    };
    let startup = (registry.startup(), registry.startup_effort());
    // A new thread's flags can be checked before anything is started
    if id.is_none()
        && let Err(e) = choose(startup)
    {
        return usage(e);
    }
    let stdin = io::stdin();
    let prompt = match cli::read_prompt(
        cli.prompt.as_deref(),
        stdin.is_terminal(),
        &mut stdin.lock(),
    ) {
        Ok(prompt) => prompt,
        Err(e) => return usage(e),
    };
    headless::run_in_daemon(&store, id, prompt, |current| {
        // The thread's own model and effort, unless -m or --effort say otherwise
        let default = registry
            .find(&format!("{}/{}", current.provider, current.id))
            .map_or(startup, |model| {
                let effort = current.effort.as_deref();
                let effort =
                    effort.and_then(|effort| model.efforts.iter().copied().find(|&l| l == effort));
                (model, effort)
            });
        choose(default).map(|(model, effort)| headless_options(cli, model, effort))
    })
}

/// The thread a headless run writes to: a new one, the project's latest (`-c`) or a named one (`--resume ID`)
fn headless_thread(registry: &llm::Registry, cli: &Cli) -> Result<headless::Thread, Exit> {
    let store = thread::ThreadStore::from_env(registry.threads().persist);
    let resume = match (headless_id(store.as_ref(), cli)?, &store) {
        (Some(id), Some(store)) => match session::open(store, id) {
            Ok(resume) => Some(resume),
            Err(e) => {
                eprintln!("capy: {e}");
                return Err(Exit::Failed);
            }
        },
        _ => None,
    };
    Ok(headless::Thread { store, resume })
}

/// Which thread `-c` or `--resume ID` names. None: a new one
fn headless_id(
    store: Option<&thread::ThreadStore>,
    cli: &Cli,
) -> Result<Option<thread::ThreadId>, Exit> {
    let usage = |e: String| {
        eprintln!("capy: {e}");
        Exit::Usage
    };
    let wanted = match cli.launch() {
        Launch::New => return Ok(None),
        Launch::Pick => return Err(usage("--resume needs a thread id with -p".into())),
        Launch::Continue => None,
        Launch::Resume(id) => Some(id),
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
            eprintln!("capy: no earlier thread in this project; starting a new one");
            Ok(None)
        }
        Err(e @ (thread::Error::NotFound(_) | thread::Error::Ambiguous(..))) => {
            Err(usage(e.to_string()))
        }
        Err(e) => {
            eprintln!("capy: {e}");
            Err(Exit::Failed)
        }
    }
}
