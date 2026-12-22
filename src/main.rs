mod agent;
mod attachment;
mod cli;
mod headless;
mod llm;
mod mcp;
mod paths;
mod prompt;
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
        None => {}
    }
    if cli.print {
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
    let options = headless::Options {
        model,
        effort,
        format: cli.output_format,
        allow_risky: cli.allow_risky,
        max_turns: cli.max_turns,
        verbose: cli.verbose,
    };
    headless::run(options, thread, prompt, registry.warning.as_deref())
}

/// The thread a headless run writes to: a new one, the project's latest (`-c`) or a named one (`--resume ID`)
fn headless_thread(registry: &llm::Registry, cli: &Cli) -> Result<headless::Thread, Exit> {
    let usage = |e: String| {
        eprintln!("capy: {e}");
        Exit::Usage
    };
    let store = thread::ThreadStore::from_env(registry.threads().persist);
    let wanted = match cli.launch() {
        Launch::New => {
            return Ok(headless::Thread {
                store,
                resume: None,
            });
        }
        Launch::Pick => return Err(usage("--resume needs a thread id with -p".into())),
        Launch::Continue => None,
        Launch::Resume(id) => Some(id),
    };
    let Some(found) = &store else {
        return Err(usage(
            "no capy home to keep threads in (set HOME or CAPY_HOME)".into(),
        ));
    };
    let cwd = std::env::current_dir()
        .map_err(|e| usage(format!("can't read the working directory: {e}")))?;
    let project = prompt::project_dir(&cwd);
    let id = match thread::pick(found, &project, wanted.as_deref()) {
        Ok(Some(id)) => id,
        Ok(None) => {
            eprintln!("capy: no earlier thread in this project; starting a new one");
            return Ok(headless::Thread {
                store,
                resume: None,
            });
        }
        Err(e @ (thread::Error::NotFound(_) | thread::Error::Ambiguous(..))) => {
            return Err(usage(e.to_string()));
        }
        Err(e) => {
            eprintln!("capy: {e}");
            return Err(Exit::Failed);
        }
    };
    match session::open(found, id) {
        Ok(resume) => Ok(headless::Thread {
            store,
            resume: Some(resume),
        }),
        Err(e) => {
            eprintln!("capy: {e}");
            Err(Exit::Failed)
        }
    }
}
