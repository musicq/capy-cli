//! The local slash commands: one table that both `App::send` (to run them) and the command popup (to list and
//! complete them) go by, so the list and the behaviour can't drift apart

use std::ops::Range;

use super::messages::Role;
use super::model_picker::ModelPicker;
use super::toast::ToastKind;
use super::{App, MARKDOWN_DEMO};

pub struct Command {
    /// With the slash, e.g. "/model"
    pub name: &'static str,
    /// One line for the popup
    pub description: &'static str,
    /// Whether the popup lists it. /md is a development demo: it runs when typed, but isn't offered
    listed: bool,
    /// The arguments the popup offers after "/name ". None = the command takes no arguments
    args: Option<Completer>,
    /// Run it. The arguments are the trimmed text after the name, None when there are none;
    /// text is the whole message as typed, for commands that echo it into the message area
    run: fn(&mut App, Option<&str>, String),
}

/// Where a command's arguments come from
struct Completer {
    /// Every value, in the order the popup shows them
    values: fn(&App) -> Vec<String>,
    /// The value in use now, marked with "●" and selected when the list opens
    current: fn(&App) -> Option<String>,
}

pub const COMMANDS: &[Command] = &[
    Command {
        name: "/model",
        description: "Switch model",
        listed: true,
        args: Some(Completer {
            values: model_names,
            current: |app| Some(app.model.name()),
        }),
        run: run_model,
    },
    Command {
        name: "/effort",
        description: "Change thinking effort",
        listed: true,
        args: Some(Completer {
            values: effort_levels,
            current: |app| app.effort_for(app.model).map(String::from),
        }),
        run: run_effort,
    },
    Command {
        name: "/config",
        description: "Show config and key sources",
        listed: true,
        args: None,
        run: |app, _, text| {
            app.messages.push(Role::User, text);
            app.messages.push(Role::Assistant, app.registry.describe());
        },
    },
    Command {
        name: "/md",
        description: "Markdown rendering demo",
        listed: false,
        args: None,
        run: |app, _, text| {
            app.messages.push(Role::User, text);
            app.messages
                .push(Role::Assistant, MARKDOWN_DEMO.to_string());
        },
    },
];

/// The command a sent message runs, with its arguments, or None when it's an ordinary message.
/// A command that takes no arguments only counts on its own: "/config please" goes to the model as today
pub fn parse(text: &str) -> Option<(&'static Command, Option<&str>)> {
    let text = text.trim();
    let (name, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let command = COMMANDS.iter().find(|command| command.name == name)?;
    let args = Some(rest.trim()).filter(|rest| !rest.is_empty());
    if args.is_some() && command.args.is_none() {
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
            app.messages.push(Role::User, text);
            app.switch_model(name);
        }
    }
}

/// Open the effort picker or apply a level directly. Both stay out of the conversation.
fn run_effort(app: &mut App, args: Option<&str>, _text: String) {
    let levels = app.effort_levels();
    let Some(current) = app.effort_for(app.model) else {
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

/// Every model `/model` can switch to, by the name it takes
fn model_names(app: &App) -> Vec<String> {
    app.registry
        .models
        .iter()
        .map(|model| model.name())
        .collect()
}

/// The thinking effort levels the current model accepts.
fn effort_levels(app: &App) -> Vec<String> {
    app.effort_levels()
        .iter()
        .copied()
        .map(String::from)
        .collect()
}

/// One row of the popup
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// What the row shows: "/model", or an argument such as "anthropic/claude-opus-5-5"
    pub label: String,
    /// The command's description; arguments have none
    pub description: Option<&'static str>,
    /// The part of label that matches what was typed (a char range), highlighted
    pub matched: Range<usize>,
    /// The value in use now (an argument only)
    pub current: bool,
    /// What Tab puts in the first line: "/model " (a space to go on to the arguments), "/config",
    /// "/model anthropic/claude-opus-5-5"
    pub completion: String,
}

impl Item {
    /// What Enter sends: the completion without a trailing space, so "/model" runs as-is and opens its picker
    pub fn run_text(&self) -> &str {
        self.completion.trim_end()
    }

    /// Whether choosing it with the mouse runs it right away. A command that takes arguments completes instead
    /// (as Tab does), so its argument list opens
    pub fn runs_on_click(&self) -> bool {
        !self.completion.ends_with(' ')
    }
}

/// The popup's rows for the input box's first line. Empty means the popup is closed
pub fn completions(app: &App, line: &str) -> Vec<Item> {
    let Some(typed) = line.strip_prefix('/') else {
        return Vec::new();
    };
    match typed.split_once(' ') {
        // Still typing the name: the listed commands it's a prefix of
        None => {
            let typed = typed.to_lowercase();
            COMMANDS
                .iter()
                .filter(|command| command.listed && command.name[1..].starts_with(&typed))
                .map(|command| Item {
                    label: command.name.to_string(),
                    description: Some(command.description),
                    matched: 0..1 + typed.chars().count(),
                    current: false,
                    completion: match command.args {
                        Some(_) => format!("{} ", command.name),
                        None => command.name.to_string(),
                    },
                })
                .collect()
        }
        // A name and a space: that command's arguments containing what's typed after it
        Some((name, filter)) => {
            let name = format!("/{name}");
            let Some(command) = COMMANDS.iter().find(|command| command.name == name) else {
                return Vec::new();
            };
            let Some(completer) = &command.args else {
                return Vec::new();
            };
            // A second word: the popup has nothing more to offer
            if filter.contains(char::is_whitespace) {
                return Vec::new();
            }
            let filter = filter.to_lowercase();
            let current = (completer.current)(app);
            (completer.values)(app)
                .into_iter()
                .filter_map(|value| {
                    let lower = value.to_lowercase();
                    let start = lower[..lower.find(&filter)?].chars().count();
                    Some(Item {
                        matched: start..start + filter.chars().count(),
                        current: current.as_deref() == Some(&value),
                        completion: format!("{name} {value}"),
                        description: None,
                        label: value,
                    })
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_finds_commands_and_their_arguments() {
        let (command, args) = parse("/model").unwrap();
        assert_eq!((command.name, args), ("/model", None));
        let (command, args) = parse("  /model  anthropic/claude-opus-5-5 ").unwrap();
        assert_eq!(
            (command.name, args),
            ("/model", Some("anthropic/claude-opus-5-5"))
        );
        assert_eq!(parse("/md").unwrap().0.name, "/md");
        // A command without arguments only counts on its own, and only exact names count
        assert!(parse("/config please").is_none());
        assert!(parse("/con").is_none());
        assert!(parse("/models").is_none());
        assert!(parse("hello /model").is_none());
    }

    #[test]
    fn item_run_text_and_click() {
        let item = |completion: &str| Item {
            label: String::new(),
            description: None,
            matched: 0..0,
            current: false,
            completion: completion.into(),
        };
        assert_eq!(item("/model ").run_text(), "/model");
        assert!(!item("/model ").runs_on_click());
        assert!(item("/config").runs_on_click());
        assert!(item("/model a/b").runs_on_click());
    }
}
