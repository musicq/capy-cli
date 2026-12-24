//! agent: start a sub-agent (docs/design/subagents.md). The session does that (session/agents.rs); this is what the model
//! reads about it, and writes

use anyhow::ensure;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse_args;
use crate::llm::{Model, Registry, ToolSpec};
use crate::subagent::{self, MAX_RUNNING};

pub const NAME: &str = "agent";

/// The end of the system prompt of a conversation that has the tool. The tool's description alone doesn't do it: models
/// that have read "look before you act" begin to search, and by then it is too late
pub const GUIDE: &str = "\n\n# Sub-agents\nBefore your first search, decide who reads. If answering a question about \
                         this code takes more than about three files, and nothing will be edited, let sub-agents read: \
                         call agent, once for each independent question, and end your reply. This goes for how \
                         something works across files, for what relies on something, and for overviews. If a file or a \
                         name to search for is all you need, or you will edit what you read, read it yourself.";

/// The longest title. It is on one line with other things
const TITLE_CHARS: usize = 60;
/// How the result of a call that started one begins
const STARTED: &str = "Started as agent ";

/// The list of models changes only with `/model`, which has a cache of its own anyway: so it never costs the cache
pub fn spec(registry: &Registry, current: &Model) -> ToolSpec {
    ToolSpec {
        name: NAME.to_string(),
        description: format!(
            "Hand a question about this workspace to a sub-agent: a separate conversation with a model that can read \
             files, list and search (and use the web tools, if you have them), and that reports back. It can't change \
             files or run commands.\n\n\
             Decide this before your first search. Start one when the answer takes reading in more than about three \
             files and you only need the answer: how something works across the code, where something is decided and \
             what relies on it, an overview for the user. That is the usual way to answer such questions, also when \
             you could read the files yourself: what you read stays in this conversation and is paid for again with \
             every request, while a report is short. Nobody has to ask you for it. For several questions that don't \
             depend on each other start one each, all in the same reply; up to {MAX_RUNNING} run at a time.\n\
             Don't start one when you know the file or a name to search for and one or two calls will do, when you \
             need the code itself, for example to edit it, or for a small task: your own grep and read_file are \
             faster and cheaper there.\n\n\
             It returns at once, and the report comes to you as a message. Meanwhile don't do the same work yourself, \
             and don't ask how far it is. If you have something else to do, do that. If only the reports are missing, \
             say so in one sentence and end your reply: you get your next turn when they are there."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "What it finds out, in 3 to 6 words, for the user"},
                "prompt": {
                    "type": "string",
                    "description": "Its task. It sees nothing of this conversation, so write down the goal, what you \
                                    know already, where to look, and what the report has to contain",
                },
                "model": {"type": "string", "description": model_description(registry, current)},
            },
            "required": ["title", "prompt"],
        }),
    }
}

fn model_description(registry: &Registry, current: &Model) -> String {
    let models = subagent::offered(registry, current);
    let list: Vec<String> = models.iter().map(|model| describe_model(model)).collect();
    format!(
        "Leave it out, and it uses the same model as you. Set it only when the user clearly said, in this \
         conversation or in their project instructions, that sub-agents or searches should use another model. Never \
         decide that yourself, not even to save money. If they want one that isn't listed here, start nothing: tell \
         them which there are and let them choose. The names, to be used exactly like this (US dollars per million \
         tokens, input / output): {}",
        list.join(", ")
    )
}

fn describe_model(model: &Model) -> String {
    let price = |price: Option<f64>| price.map(|usd| format!("${usd}"));
    match (price(model.price.input), price(model.price.output)) {
        (Some(input), Some(output)) => format!("{} ({input} / {output})", model.name()),
        _ => format!("{} (price unknown)", model.name()),
    }
}

#[derive(Debug, Deserialize)]
pub struct Args {
    pub title: String,
    pub prompt: String,
    pub model: Option<String>,
}

pub fn parse(arguments: &Value) -> anyhow::Result<Args> {
    let mut args: Args = parse_args(arguments)?;
    ensure!(!args.prompt.trim().is_empty(), "`prompt` is empty");
    args.title = one_line(&args.title);
    if args.title.is_empty() {
        args.title = one_line(&args.prompt);
    }
    // Some models fill in every field
    args.model = args.model.filter(|name| !name.trim().is_empty());
    Ok(args)
}

pub fn one_line(title: &str) -> String {
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    match title.char_indices().nth(TITLE_CHARS) {
        Some((end, _)) => format!("{}…", title[..end].trim_end()),
        None => title,
    }
}

/// What the call returns
pub fn started(id: u64, model: Option<&str>) -> String {
    let with = model.map_or(String::new(), |model| format!(" with {model}"));
    format!(
        "{STARTED}{id}{with}. Its report comes to you as a message. Don't do its work yourself meanwhile, and don't ask \
         how far it is"
    )
}

/// The agent's number, if the result says that one was started
pub fn number(result: &str) -> Option<&str> {
    let rest = result.strip_prefix(STARTED)?;
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    (end > 0).then_some(&rest[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_tidied() {
        let args = |value| parse(&value);
        let ok =
            args(json!({"title": " Find\n the  callers ", "prompt": "Look", "model": ""})).unwrap();
        assert_eq!((ok.title.as_str(), ok.model), ("Find the callers", None));
        let long = args(json!({"title": "x".repeat(200), "prompt": "Look"})).unwrap();
        assert_eq!(long.title.chars().count(), TITLE_CHARS + 1);
        let untitled = args(json!({"title": "", "prompt": "Look around"})).unwrap();
        assert_eq!(untitled.title, "Look around");
        assert!(args(json!({"title": "x", "prompt": " "})).is_err());
        assert!(args(json!({"title": "x"})).is_err());
    }

    #[test]
    fn a_result_has_the_number() {
        assert_eq!(number(&started(12, None)), Some("12"));
        assert_eq!(number(&started(3, Some("test/small"))), Some("3"));
        assert_eq!(number("Error: 4 agents are running"), None);
    }
}
