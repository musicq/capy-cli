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

use cli::Cli;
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
    if let Some(cli::Command::Update(args)) = &cli.command {
        return update::command(args);
    }
    if cli.print {
        return print(cli).into();
    }
    match ui::run() {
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
    let (model, effort) =
        match cli::choose_model(registry, cli.model.as_deref(), cli.effort.as_deref()) {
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
    headless::run(options, prompt, registry.warning.as_deref())
}
