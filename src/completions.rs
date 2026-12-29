//! `capy completions bash|zsh|fish`: the script that lets a shell complete capy's commands and flags. clap_complete
//! writes it from the same struct that parses the command line (cli.rs), so the two can't differ. Where the script goes
//! is in README.md: capy only prints it.

use std::io::{self, Write};
use std::process::ExitCode;

use clap::{Arg, Args, Command, CommandFactory, ValueEnum};
use clap_complete::{Shell, generate};

use crate::cli::Cli;
use crate::headless;

#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct CompletionsArgs {
    /// The shell to print the script for
    #[arg(value_enum)]
    shell: For,
}

/// clap_complete knows two more, which nobody has tried with capy
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum For {
    Bash,
    Zsh,
    Fish,
}

pub fn run(args: &CompletionsArgs) -> ExitCode {
    match io::stdout().write_all(&script(args.shell)) {
        Ok(()) => ExitCode::SUCCESS,
        // `capy completions zsh | head`
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            headless::say(format!("couldn't print the script: {e}"));
            ExitCode::FAILURE
        }
    }
}

/// Made in memory first: `generate` panics when it can't write
fn script(shell: For) -> Vec<u8> {
    let shell = match shell {
        For::Bash => Shell::Bash,
        For::Zsh => Shell::Zsh,
        For::Fish => Shell::Fish,
    };
    let mut script = Vec::new();
    generate(shell, &mut visible(&Cli::command()), "capy", &mut script);
    script
}

/// The command without its hidden flags and subcommands: clap_complete doesn't leave them out, and clap can't take one
/// out of a command, so this builds another
fn visible(command: &Command) -> Command {
    // clap wants names that live as long as the program. This one prints and ends, so a few bytes can stay
    let name: &'static str = command.get_name().to_string().leak();
    // Nor the message: no shell can complete it, and zsh would offer files where the commands belong
    let message = |arg: &Arg| arg.is_positional() && command.has_subcommands();
    let args = command.get_arguments();
    let args = args.filter(|arg| !arg.is_hide_set() && !message(arg));
    let commands = command.get_subcommands().filter(|c| !c.is_hide_set());
    let mut shown = Command::new(name)
        .args(args.cloned())
        .subcommands(commands.map(visible));
    if let Some(about) = command.get_about() {
        shown = shown.about(about.clone());
    }
    if command.get_version().is_some() {
        shown = shown.version(crate::proto::VERSION);
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn text(shell: For) -> String {
        String::from_utf8(script(shell)).unwrap()
    }

    #[test]
    fn every_command_and_flag_is_in_it_but_no_hidden_one() {
        for shell in For::value_variants() {
            let script = text(*shell);
            for known in [
                "threads",
                "attach",
                "completions",
                "prune",
                "force",
                "resume",
            ] {
                assert!(script.contains(known), "{shell:?}: {known}");
            }
            for hidden in ["restore-ui", "daemon", "preflight", "adopt"] {
                assert!(!script.contains(hidden), "{shell:?}: {hidden}");
            }
        }
    }

    #[test]
    fn a_command_is_completed_where_a_message_could_stand() {
        // As bash and fish do it when Tab is pressed after `capy thr`. zsh only does it in a terminal
        let bash = r#"source /dev/stdin; COMP_WORDS=(capy thr); COMP_CWORD=1; _capy capy thr capy; echo "${COMPREPLY[@]}""#;
        let fish = "source; complete -C 'capy thr'";
        for (shell, program, does) in [(For::Bash, "bash", bash), (For::Fish, "fish", fish)] {
            if let Some((ok, stdout, stderr)) = feed(program, &["-c", does], shell) {
                assert!(ok && stdout.starts_with("threads"), "{stdout}{stderr}");
            }
        }
        assert!(text(For::Zsh).contains("\":: :_capy_commands\" \\\n\"*::: :->capy\""));
        assert!(!text(For::Zsh).contains("::prompt"));
    }

    #[test]
    fn each_shell_accepts_its_script() {
        for (shell, program) in [(For::Bash, "bash"), (For::Zsh, "zsh"), (For::Fish, "fish")] {
            // -n: read it, run nothing
            if let Some((ok, _, stderr)) = feed(program, &["-n"], shell) {
                assert!(ok && stderr.is_empty(), "{program}: {stderr}");
            }
        }
    }

    /// Run the shell with the script on stdin: whether it went well, stdout, stderr. None: it isn't installed
    fn feed(program: &str, args: &[&str], shell: For) -> Option<(bool, String, String)> {
        // A home of its own: fish makes files there, and nobody's startup files may matter
        let home = tempfile::tempdir().unwrap();
        let child = std::process::Command::new(program)
            .args(args)
            .env("HOME", home.path())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("ZDOTDIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                crate::not_tested::not_tested(format_args!("no {program} here"));
                return None;
            }
            Err(e) => panic!("{program}: {e}"),
        };
        // Taken out and dropped, which ends the shell's input
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&script(shell)).unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        let text = |bytes| String::from_utf8_lossy(bytes).into_owned();
        let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
        Some((output.status.success(), stdout, stderr))
    }
}
