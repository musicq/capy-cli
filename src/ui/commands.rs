//! The local slash commands: one table that both `App::send` (to run them) and the command popup (to list them)
//! go by, so the list and the behaviour can't drift apart

use std::ops::Range;

use super::messages::Role;
use super::palette::{Page, Picker};
use super::{App, MARKDOWN_DEMO};
use crate::session::{SkillInfo, Topic};

/// The category of every skill in the command palette
const SKILL_CATEGORY: &str = "skill";

/// `/update`. Whether it can run now is for restart.rs to say
pub const UPDATE: &str = "/update";

/// `/undo` and `/redo` (undo.rs)
pub const UNDO: &str = "/undo";
pub const REDO: &str = "/redo";

pub struct Command {
    /// With the slash, e.g. "/model"
    pub name: &'static str,
    /// What it's about, shown in front of the name. The table keeps each category's commands together
    category: &'static str,
    /// One line for the popup
    pub description: &'static str,
    /// Whether the popup lists it. /md is a development demo: it runs when typed, but isn't offered
    listed: bool,
    /// Whether it takes arguments when typed by hand ("/model anthropic/claude-opus-5-5", "/effort max").
    /// The popup never lists arguments: choosing /model or /effort there opens its page
    takes_args: bool,
    /// Whether it only looks, and so also runs while a reply is running
    pub during_reply: bool,
    /// Whether it opens a page of the command palette when it has no arguments
    pub has_page: bool,
    /// Run it. The arguments are the trimmed text after the name, None when there are none;
    /// text is the whole command as typed, for commands that echo it into the message area.
    /// An error says why nothing happened; whoever ran it shows it, in the palette when it's open
    run: fn(&mut App, Option<&str>, String) -> Result<(), String>,
}

pub const COMMANDS: &[Command] = &[
    Command {
        name: "/new",
        category: "thread",
        description: "Start a new thread",
        listed: true,
        takes_args: false,
        during_reply: false,
        has_page: false,
        run: |app, _, _| app.new_thread(),
    },
    Command {
        name: "/resume",
        category: "thread",
        description: "Resume an earlier thread",
        listed: true,
        takes_args: true,
        during_reply: false,
        has_page: true,
        run: |app, args, _| match args {
            None => app.open_threads(),
            Some(prefix) => app.resume_by_prefix(prefix),
        },
    },
    Command {
        name: "/compact",
        category: "thread",
        description: "Summarize the conversation to free up context",
        listed: true,
        takes_args: true,
        during_reply: false,
        has_page: false,
        run: |app, args, _| app.compact(args),
    },
    Command {
        name: UNDO,
        category: "thread",
        description: "Take back your last message and its changes",
        listed: true,
        takes_args: false,
        during_reply: false,
        has_page: false,
        run: |app, _, _| app.open_undo(),
    },
    Command {
        name: REDO,
        category: "thread",
        description: "Put back what /undo took",
        listed: true,
        takes_args: false,
        during_reply: false,
        has_page: false,
        run: |app, _, _| app.redo(),
    },
    Command {
        name: "/diff",
        category: "thread",
        description: "Show what changed in the files",
        listed: true,
        takes_args: true,
        during_reply: true,
        has_page: true,
        run: |app, args, _| match args {
            None => app.open_diff(false),
            Some("all") => app.open_diff(true),
            Some(_) => Err("/diff takes all, for the whole thread".into()),
        },
    },
    Command {
        name: "/model",
        category: "agent",
        description: "Switch model",
        listed: true,
        takes_args: true,
        during_reply: false,
        has_page: true,
        run: run_model,
    },
    Command {
        name: "/effort",
        category: "agent",
        description: "Change thinking effort",
        listed: true,
        takes_args: true,
        during_reply: false,
        has_page: true,
        run: run_effort,
    },
    Command {
        name: "/tasks",
        category: "agent",
        description: "Show agents and background tasks",
        listed: true,
        takes_args: false,
        during_reply: true,
        has_page: true,
        run: |app, _, _| app.open_tasks(),
    },
    Command {
        name: "/sandbox",
        category: "agent",
        description: "Show what commands can reach",
        listed: true,
        takes_args: true,
        during_reply: true,
        has_page: true,
        run: |app, args, _| match args {
            None => app.open_sandbox(),
            Some("on") => app.set_sandbox(true),
            Some("off") => app.set_sandbox(false),
            Some(_) => Err("/sandbox takes on or off".into()),
        },
    },
    Command {
        name: "/allow",
        category: "agent",
        description: "Open a folder, a file or $NAME to commands",
        listed: true,
        takes_args: true,
        during_reply: true,
        has_page: true,
        run: |app, args, _| match args {
            None => app.open_sandbox(),
            Some(args) => app.allow(args),
        },
    },
    Command {
        name: "/skills",
        category: "agent",
        description: "List loaded skills",
        listed: true,
        takes_args: false,
        during_reply: true,
        has_page: true,
        run: |app, _, _| app.open_info("Skills", Topic::Skills),
    },
    Command {
        name: "/mcp",
        category: "agent",
        description: "Show MCP servers and tools",
        listed: true,
        takes_args: false,
        during_reply: true,
        has_page: true,
        run: |app, _, _| app.open_info("MCP", Topic::Mcp),
    },
    Command {
        name: "/help",
        category: "capy",
        description: "Show the keys and the commands",
        listed: true,
        takes_args: false,
        during_reply: true,
        has_page: true,
        run: |app, _, _| {
            app.open_help();
            Ok(())
        },
    },
    Command {
        name: "/config",
        category: "capy",
        description: "Show config and key sources",
        listed: true,
        takes_args: false,
        during_reply: true,
        has_page: true,
        run: |app, _, _| app.open_info("Config", Topic::Config),
    },
    Command {
        name: UPDATE,
        category: "capy",
        description: "Restart into a new version",
        listed: true,
        takes_args: false,
        during_reply: false,
        has_page: false,
        run: |app, _, _| app.update_and_restart(),
    },
    Command {
        name: "/md",
        category: "capy",
        description: "Markdown rendering demo",
        listed: false,
        takes_args: false,
        during_reply: false,
        has_page: false,
        run: |app, _, text| {
            app.messages.push_local(Role::User, text);
            app.messages
                .push_local(Role::Assistant, MARKDOWN_DEMO.to_string());
            Ok(())
        },
    },
];

/// The names and descriptions of those that the popup lists
pub fn listed() -> impl Iterator<Item = (&'static str, &'static str)> {
    let listed = COMMANDS.iter().filter(|command| command.listed);
    listed.map(|command| (command.name, command.description))
}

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
pub fn run(
    app: &mut App,
    command: &Command,
    args: Option<&str>,
    text: String,
) -> Result<(), String> {
    (command.run)(app, args, text)
}

/// /model without a name opens its page and adds nothing to the conversation; with a name it switches directly
fn run_model(app: &mut App, args: Option<&str>, text: String) -> Result<(), String> {
    match args.and_then(|args| args.split_whitespace().next()) {
        None => app.open_models(),
        Some(name) => {
            app.messages.push_local(Role::User, text);
            app.switch_model(name);
            Ok(())
        }
    }
}

/// Open the effort page or apply a level directly. Both stay out of the conversation.
fn run_effort(app: &mut App, args: Option<&str>, _text: String) -> Result<(), String> {
    let levels = app.effort_levels();
    let Some(current) = app.model.effort else {
        return Err(format!("{} has no effort setting", app.model.id));
    };
    let Some(argument) = args else {
        app.open_page(Page::Picker(Picker::efforts(levels, current)));
        return Ok(());
    };
    match levels.iter().copied().find(|&level| level == argument) {
        Some(level) => app.confirm_effort(level),
        None => Err(format!("Unknown effort. Choose {}", levels.join(", "))),
    }
}

/// One row of the popup: a command or skill. Tab, Enter and a click all run it as if typed
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// The command's name, "/model": also what choosing it sends
    pub label: String,
    pub category: &'static str,
    pub description: String,
    /// The part of the name (label without its slash) that matches what was typed, as bytes. Empty when only the
    /// category matches
    pub matched: Range<usize>,
    /// How many bytes at the start of category match
    pub category_matched: usize,
}

impl Item {
    /// The name without its slash, as the palette shows it
    pub fn name(&self) -> &str {
        &self.label[1..]
    }
}

/// The popup's rows for the input box's first line: the listed built-in commands and then the loaded skills (skipping
/// any whose name collides with a built-in command) that have what's typed in their name or at the start of their
/// category. Names that start with it come first.
/// Empty means the popup is closed, including once a space follows the name (arguments are typed by hand)
pub fn completions(line: &str, skills: &[SkillInfo]) -> Vec<Item> {
    let Some(typed) = line.strip_prefix('/') else {
        return Vec::new();
    };
    if typed.contains(char::is_whitespace) {
        return Vec::new();
    }
    let typed = typed.to_lowercase();
    // An unlisted command typed in full: Enter runs it, not a skill that happens to match
    if COMMANDS.iter().any(|c| !c.listed && c.name[1..] == typed) {
        return Vec::new();
    }
    let builtins = COMMANDS
        .iter()
        .filter(|command| command.listed)
        .map(|command| {
            (
                command.name.to_string(),
                command.category,
                command.description,
            )
        });
    let skills = skills
        .iter()
        .map(|skill| {
            (
                format!("/{}", skill.name),
                SKILL_CATEGORY,
                skill.description.as_str(),
            )
        })
        .filter(|(label, ..)| !is_builtin(label));
    let (mut first, mut rest) = (Vec::new(), Vec::new());
    for (label, category, description) in builtins.chain(skills) {
        let found = label[1..].find(&typed);
        let in_category = category.starts_with(&typed);
        if found.is_none() && !in_category {
            continue;
        }
        let item = Item {
            category,
            description: description.to_string(),
            matched: found.map_or(0..0, |at| at..at + typed.len()),
            category_matched: if in_category { typed.len() } else { 0 },
            label,
        };
        if found == Some(0) {
            first.push(item);
        } else {
            rest.push(item);
        }
    }
    first.append(&mut rest);
    first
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
        let (command, args) = parse("/compact keep the API decisions").unwrap();
        assert_eq!(
            (command.name, args),
            ("/compact", Some("keep the API decisions"))
        );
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
                "/new", "/resume", "/compact", "/undo", "/redo", "/diff", "/model", "/effort",
                "/tasks", "/sandbox", "/allow", "/skills", "/mcp", "/help", "/config", "/update"
            ]
        );
        assert_eq!(names("/ef"), ["/effort"]);
        assert_eq!(names("/E")[0], "/effort");
        assert!(names("/model ").is_empty());
        assert!(names("/effort m").is_empty());
        assert_eq!(names("/md"), Vec::<String>::new());
        assert!(names("model").is_empty());
    }

    #[test]
    fn matching_is_on_any_part_of_the_name_or_the_start_of_the_category() {
        let catalog = infos(&SkillCatalog::from_skills(
            vec![skill("cmd-tool", "x"), skill("new-model", "x")],
            None,
        ));
        let names = |line| {
            completions(line, &catalog)
                .into_iter()
                .map(|item| item.label)
                .collect::<Vec<_>>()
        };
        // Names that start with it first, then the rest, each in the list's order
        assert_eq!(
            names("/M"),
            [
                "/model",
                "/mcp",
                "/resume",
                "/compact",
                "/cmd-tool",
                "/new-model"
            ]
        );
        // Categories match from their start only
        assert_eq!(
            names("/thr"),
            ["/new", "/resume", "/compact", "/undo", "/redo", "/diff"]
        );
        assert!(names("/hread").is_empty());
        assert_eq!(names("/skill"), ["/skills", "/cmd-tool", "/new-model"]);
        // What matched, for the highlight
        let items = completions("/mod", &catalog);
        assert_eq!(
            (items[0].matched.clone(), items[0].category_matched),
            (0..3, 0)
        );
        assert_eq!(items[1].matched, 4..7);
        let items = completions("/thr", &catalog);
        assert_eq!(
            (items[0].matched.clone(), items[0].category_matched),
            (0..0, 3)
        );
        // A hidden command typed in full isn't taken over by a skill with it in its name
        assert!(names("/md").is_empty());
    }

    #[test]
    fn every_command_has_its_category_and_skills_have_theirs() {
        let catalog = infos(&SkillCatalog::from_skills(vec![skill("alpha", "x")], None));
        let categories: Vec<_> = completions("/", &catalog)
            .into_iter()
            .map(|item| item.category)
            .collect();
        assert_eq!(
            categories,
            [
                "thread", "thread", "thread", "thread", "thread", "thread", "agent", "agent",
                "agent", "agent", "agent", "agent", "agent", "capy", "capy", "capy", "skill"
            ]
        );
    }

    #[test]
    fn the_popup_lists_skills_after_builtins_and_skips_collisions() {
        let catalog = infos(&SkillCatalog::from_skills(
            vec![
                skill("review", "Review code"),
                skill("alpha", "Short"),
                // Collides with built-in commands (both listed and unlisted)
                skill("config", "Should be hidden"),
                skill("md", "Should also be hidden"),
            ],
            None,
        ));
        let items = completions("/", &catalog);
        let labels: Vec<&str> = items[16..].iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["/alpha", "/review"]);
        assert_eq!(items[17].description, "Review code");
        let found = completions("/Rev", &catalog);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label, "/review");
    }
}
