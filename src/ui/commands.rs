//! The local slash commands: one table that both `App::send` (to run them) and the command popup (to list them)
//! go by, so the list and the behaviour can't drift apart

use std::ops::Range;

use super::messages::Role;
use super::model_picker::ModelPicker;
use super::toast::ToastKind;
use super::{App, MARKDOWN_DEMO};
use crate::session::{SkillInfo, Topic};
use crate::skills;

/// Maximum terminal columns for a skill description in the slash popup.
const SKILL_DESCRIPTION_WIDTH: usize = 56;

/// `/update`. App handles it before a message is sent, so that a draft below it stays (see restart.rs)
pub const UPDATE: &str = "/update";

pub struct Command {
    /// With the slash, e.g. "/model"
    pub name: &'static str,
    /// One line for the popup
    pub description: &'static str,
    /// Whether the popup lists it. /md is a development demo: it runs when typed, but isn't offered
    listed: bool,
    /// Whether it takes arguments when typed by hand ("/model anthropic/claude-opus-5-5", "/effort max").
    /// The popup never lists arguments: choosing /model or /effort there opens its picker
    takes_args: bool,
    /// Run it. The arguments are the trimmed text after the name, None when there are none;
    /// text is the whole message as typed, for commands that echo it into the message area
    run: fn(&mut App, Option<&str>, String),
}

pub const COMMANDS: &[Command] = &[
    Command {
        name: "/model",
        description: "Switch model",
        listed: true,
        takes_args: true,
        run: run_model,
    },
    Command {
        name: "/effort",
        description: "Change thinking effort",
        listed: true,
        takes_args: true,
        run: run_effort,
    },
    Command {
        name: "/config",
        description: "Show config and key sources",
        listed: true,
        takes_args: false,
        run: |app, _, text| {
            app.messages.push_local(Role::User, text);
            let markdown = app.info(Topic::Config);
            app.messages.push_local(Role::Assistant, markdown);
        },
    },
    Command {
        name: "/skills",
        description: "List loaded skills",
        listed: true,
        takes_args: false,
        run: |app, _, text| {
            app.messages.push_local(Role::User, text);
            let markdown = app.info(Topic::Skills);
            app.messages.push_local(Role::Assistant, markdown);
        },
    },
    Command {
        name: "/mcp",
        description: "Show MCP servers and tools",
        listed: true,
        takes_args: false,
        run: |app, _, text| {
            app.messages.push_local(Role::User, text);
            let markdown = app.info(Topic::Mcp);
            app.messages.push_local(Role::Assistant, markdown);
        },
    },
    Command {
        name: "/new",
        description: "Start a new thread",
        listed: true,
        takes_args: false,
        run: |app, _, _| app.new_thread(),
    },
    Command {
        name: "/resume",
        description: "Resume an earlier thread",
        listed: true,
        takes_args: true,
        run: |app, args, _| match args {
            None => app.open_thread_picker(),
            Some(prefix) => app.resume_by_prefix(prefix),
        },
    },
    Command {
        name: UPDATE,
        description: "Restart into a new version",
        listed: true,
        takes_args: false,
        run: |app, _, _| app.update_and_restart(),
    },
    Command {
        name: "/md",
        description: "Markdown rendering demo",
        listed: false,
        takes_args: false,
        run: |app, _, text| {
            app.messages.push_local(Role::User, text);
            app.messages
                .push_local(Role::Assistant, MARKDOWN_DEMO.to_string());
        },
    },
];

/// Whether `slash_name` (including leading `/`) is a built-in command name.
/// Built-in commands always take precedence over skills with the same name.
pub fn is_builtin(slash_name: &str) -> bool {
    COMMANDS.iter().any(|command| command.name == slash_name)
}

/// The command a sent message runs, with its arguments, or None when it's an ordinary message.
/// A command that takes no arguments only counts on its own: "/config please" goes to the model as today
pub fn parse(text: &str) -> Option<(&'static Command, Option<&str>)> {
    let text = text.trim();
    let (name, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let command = COMMANDS.iter().find(|command| command.name == name)?;
    let args = Some(rest.trim()).filter(|rest| !rest.is_empty());
    if args.is_some() && !command.takes_args {
        return None;
    }
    Some((command, args))
}

/// Run a parsed command
pub fn run(app: &mut App, command: &Command, args: Option<&str>, text: String) {
    (command.run)(app, args, text)
}

/// /model without a name opens the picker and adds nothing to the conversation; with a name it switches directly
fn run_model(app: &mut App, args: Option<&str>, text: String) {
    match args.and_then(|args| args.split_whitespace().next()) {
        None => app.open_picker(),
        Some(name) => {
            app.messages.push_local(Role::User, text);
            app.switch_model(name);
        }
    }
}

/// Open the effort picker or apply a level directly. Both stay out of the conversation.
fn run_effort(app: &mut App, args: Option<&str>, _text: String) {
    let levels = app.effort_levels();
    let Some(current) = app.model.effort else {
        app.toast.show(
            ToastKind::Error,
            format!("{} has no effort setting", app.model.id),
        );
        return;
    };
    match args {
        None => app.picker = Some(ModelPicker::efforts(levels, current)),
        Some(argument) => match levels.iter().copied().find(|&level| level == argument) {
            Some(level) => app.confirm_effort(level),
            None => app.toast.show(
                ToastKind::Error,
                format!("Unknown effort. Choose {}", levels.join(", ")),
            ),
        },
    }
}

/// One row of the popup: a command or skill. Tab, Enter and a click all run it as if typed
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// The command's name, "/model": also what choosing it sends
    pub label: String,
    pub description: String,
    /// The part of label that matches what was typed (a char range), highlighted
    pub matched: Range<usize>,
}

/// The popup's rows for the input box's first line: the listed built-in commands whose name starts with what's typed,
/// followed by matching loaded skills (skipping any skill whose name collides with a built-in command).
/// Empty means the popup is closed, including once a space follows the name (arguments are typed by hand)
pub fn completions(line: &str, skills: &[SkillInfo]) -> Vec<Item> {
    let Some(typed) = line.strip_prefix('/') else {
        return Vec::new();
    };
    if typed.contains(char::is_whitespace) {
        return Vec::new();
    }
    let typed = typed.to_lowercase();
    let matched = 0..1 + typed.chars().count();
    let mut items: Vec<Item> = COMMANDS
        .iter()
        .filter(|command| command.listed && command.name[1..].starts_with(&typed))
        .map(|command| Item {
            label: command.name.to_string(),
            description: command.description.to_string(),
            matched: matched.clone(),
        })
        .collect();
    for skill in skills {
        let label = format!("/{}", skill.name);
        if is_builtin(&label) || !skill.name.starts_with(&typed) {
            continue;
        }
        items.push(Item {
            label,
            description: skills::truncate_description(&skill.description, SKILL_DESCRIPTION_WIDTH),
            matched: matched.clone(),
        });
    }
    items
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::skills::{Skill, SkillCatalog, SkillKind, SkillSource};

    /// What the session tells the client about a catalog's skills
    fn infos(catalog: &SkillCatalog) -> Vec<SkillInfo> {
        catalog
            .skills()
            .iter()
            .map(|skill| SkillInfo {
                name: skill.name.clone(),
                description: skill.description.clone(),
            })
            .collect()
    }

    fn skill(name: &str, description: &str) -> Skill {
        Skill {
            name: name.into(),
            description: description.into(),
            source: SkillSource::Project {
                kind: SkillKind::Capy,
                location: None,
            },
            path: PathBuf::from(format!("/repo/.capy/skills/{name}/SKILL.md")),
            dir: PathBuf::from(format!("/repo/.capy/skills/{name}")),
            shadowed: Vec::new(),
        }
    }

    #[test]
    fn parse_finds_commands_and_their_arguments() {
        let (command, args) = parse("/model").unwrap();
        assert_eq!((command.name, args), ("/model", None));
        let (command, args) = parse("  /model  anthropic/claude-opus-5-5 ").unwrap();
        assert_eq!(
            (command.name, args),
            ("/model", Some("anthropic/claude-opus-5-5"))
        );
        assert_eq!(parse("/skills").unwrap().0.name, "/skills");
        assert!(parse("/skills extra").is_none());
        assert_eq!(parse("/md").unwrap().0.name, "/md");
        assert_eq!(parse("/new").unwrap().0.name, "/new");
        assert!(parse("/new thread please").is_none());
        assert_eq!(parse("/update").unwrap().0.name, "/update");
        assert!(parse("/update the readme").is_none());
        let (command, args) = parse("/resume 0193a5b2").unwrap();
        assert_eq!((command.name, args), ("/resume", Some("0193a5b2")));
        assert_eq!(parse("/resume").unwrap().1, None);
        // A command without arguments only counts on its own, and only exact names count
        assert!(parse("/config please").is_none());
        assert!(parse("/con").is_none());
        assert!(parse("/models").is_none());
        assert!(parse("hello /model").is_none());
    }

    #[test]
    fn the_popup_lists_commands_only() {
        let empty = infos(&SkillCatalog::default());
        let names = |line| {
            completions(line, &empty)
                .into_iter()
                .map(|item| item.label)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names("/"),
            [
                "/model", "/effort", "/config", "/skills", "/mcp", "/new", "/resume", "/update"
            ]
        );
        assert_eq!(names("/u"), ["/update"]);
        assert_eq!(names("/m"), ["/model", "/mcp"]);
        assert_eq!(names("/n"), ["/new"]);
        assert_eq!(names("/r"), ["/resume"]);
        assert_eq!(names("/E"), ["/effort"]);
        assert_eq!(names("/s"), ["/skills"]);
        assert!(names("/model ").is_empty());
        assert!(names("/effort m").is_empty());
        assert_eq!(names("/md"), Vec::<String>::new());
        assert!(names("model").is_empty());
    }

    #[test]
    fn the_popup_lists_skills_after_builtins_with_truncation_and_collision_skip() {
        let long_desc = "A very long skill description that definitely exceeds fifty-six display columns in the popup";
        let catalog = infos(&SkillCatalog::from_skills(
            vec![
                skill("review", long_desc),
                skill("alpha", "Short\n  description"),
                // Collides with built-in commands (both listed and unlisted)
                skill("config", "Should be hidden"),
                skill("md", "Should also be hidden"),
            ],
            None,
        ));
        let items = completions("/", &catalog);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "/model", "/effort", "/config", "/skills", "/mcp", "/new", "/resume", "/update",
                "/alpha", "/review"
            ]
        );
        assert_eq!(items[8].description, "Short description");
        assert!(items[9].description.ends_with('…'));
        assert!(items[9].description.len() <= SKILL_DESCRIPTION_WIDTH + '…'.len_utf8());
        assert_eq!(
            completions("/Rev", &catalog)
                .into_iter()
                .map(|i| i.label)
                .collect::<Vec<_>>(),
            ["/review"]
        );
        assert!(completions("/md", &catalog).is_empty());
    }
}
