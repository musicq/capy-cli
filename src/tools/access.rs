//! request_access: ask the user to open something that the sandbox closes (docs/design/sandbox.md, section 6). The session
//! asks (session/access.rs); this is what the model reads about it, and writes

use anyhow::ensure;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse_args;
use crate::llm::{ToolCall, ToolSpec};
use crate::sandbox::Plan;
use crate::sandbox::rules::Why;

pub const TOOL: &str = "request_access";

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: TOOL.to_string(),
        description: "Ask the user to open something that is closed to you: a file or folder outside this project, a \
                      variable that is hidden from commands, or a service. Call it only when the task can't be done \
                      without that, and name the narrowest thing that is enough: a file rather than its folder. Don't \
                      call it to find out whether something exists, or for a file that a program could do without. The \
                      user sees your reason and decides, and may say no: then go on without it, don't ask again, and \
                      don't look for another way."
            .to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "what": {
                    "type": "string",
                    "description": "One path (~ is the home folder), a variable as $NAME, or one of: ssh (git over ssh), \
                                    gpg (signed commits), gh (GitHub's command and login), keychain, docker, clipboard, \
                                    apps (opening apps and links)",
                },
                "write": {"type": "boolean", "description": "Also change what is there. Default false"},
                "reason": {
                    "type": "string",
                    "description": "What you need it for, in one short sentence in the user's language",
                },
            },
            "required": ["what", "reason"],
        }),
    }
}

/// What a call asks the user to open
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Request {
    pub what: String,
    #[serde(default)]
    pub write: bool,
    /// The model's words
    #[serde(default)]
    pub reason: Option<String>,
}

pub fn parse(arguments: &Value) -> anyhow::Result<Request> {
    let request: Request = parse_args(arguments)?;
    ensure!(!request.what.trim().is_empty(), "`what` is empty");
    Ok(request)
}

/// The model's words on one line, so that they can't look like more of the panel
pub fn reason(text: &str) -> String {
    const CHARS: usize = 200;
    let words: Vec<&str> = text.split_whitespace().collect();
    let text: String = words
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    match text.char_indices().nth(CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// What a call to change a file needs: that is one named file, so it asks without a detour
pub fn for_file(call: &ToolCall, plan: &Plan) -> Option<Request> {
    if !matches!(call.name.as_str(), "write_file" | "edit_file") {
        return None;
    }
    let call = super::from_home(call, plan);
    let path = call.arguments.get("path").and_then(Value::as_str)?;
    let closed = plan.check(path.as_ref(), true).err()?;
    // Keys and capy's own files are never opened. The call says so when it runs
    (closed.why == Why::Outside && closed.shown.contains('/')).then_some(Request {
        what: closed.shown,
        write: true,
        reason: None,
    })
}

/// `Open for reading in this thread. …`: the first sentence
pub fn summarize(result: &str) -> String {
    let first = result.lines().next().unwrap_or("");
    let end = first
        .find(". ")
        .unwrap_or(first.trim_end_matches('.').len());
    first[..end].to_string()
}
