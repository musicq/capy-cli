//! edit_file: replace one piece of text in a file with another. Needs the user's approval.
//!
//! It finds and replaces the original text instead of replacing by line number: line numbers may have changed
//! since the model read the file, while text that doesn't match fails loudly instead of editing the wrong place. The text must occur exactly once unless replace_all is set

use anyhow::{Context as _, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse_args;
use crate::llm::ToolSpec;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "edit_file".to_string(),
        description: "Replace text in an existing file. old_string must match the file exactly \
                      (including indentation, without the line numbers read_file shows) and \
                      must occur exactly once, unless replace_all is true. Include enough \
                      surrounding lines to make it unique. Read the file before editing it."
            .to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the working directory or absolute"},
                "old_string": {"type": "string", "description": "The exact text to replace"},
                "new_string": {"type": "string", "description": "The text to put in its place"},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence. Default false"},
            },
            "required": ["path", "old_string", "new_string"],
        }),
    }
}

#[derive(Deserialize)]
struct Args {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

pub async fn run(arguments: &Value) -> anyhow::Result<String> {
    let args: Args = parse_args(arguments)?;
    let text = tokio::fs::read_to_string(&args.path)
        .await
        .with_context(|| format!("cannot read {}", args.path))?;
    let (new_text, count) = replace(&text, &args.old_string, &args.new_string, args.replace_all)?;
    tokio::fs::write(&args.path, new_text)
        .await
        .with_context(|| format!("cannot write {}", args.path))?;
    Ok(format!("Edited {} ({count} replacement(s))", args.path))
}

/// The pure string part, split out so it's easy to test
fn replace(text: &str, old: &str, new: &str, all: bool) -> anyhow::Result<(String, usize)> {
    if old.is_empty() {
        bail!("old_string must not be empty");
    }
    let count = text.matches(old).count();
    match count {
        0 => bail!(
            "old_string was not found in the file. Use read_file to check the current content, mind indentation and spaces"
        ),
        1 => Ok((text.replacen(old, new, 1), 1)),
        _ if all => Ok((text.replace(old, new), count)),
        _ => bail!(
            "old_string occurs {count} times in the file. Include more surrounding lines to make it unique, \
             or set replace_all: true to replace all of them"
        ),
    }
}

/// Shown to the user before approval: which lines are removed and which are added
pub fn preview(arguments: &Value) -> String {
    let Ok(args) = parse_args::<Args>(arguments) else {
        return String::new();
    };
    let mut out = String::new();
    for (sign, text) in [("-", &args.old_string), ("+", &args.new_string)] {
        let lines: Vec<&str> = text.lines().collect();
        for line in lines.iter().take(super::PREVIEW_LINES) {
            out.push_str(&format!("{sign} {line}\n"));
        }
        if lines.len() > super::PREVIEW_LINES {
            out.push_str("…\n");
        }
    }
    if args.replace_all {
        out.push_str("(replace all)\n");
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_exactly_once() {
        assert_eq!(
            replace("a b c", "b", "x", false).unwrap(),
            ("a x c".to_string(), 1)
        );
        assert!(replace("a b c", "z", "x", false).is_err());
        assert!(replace("b b", "b", "x", false).is_err());
        assert_eq!(
            replace("b b", "b", "x", true).unwrap(),
            ("x x".to_string(), 2)
        );
        assert!(replace("abc", "", "x", false).is_err());
    }
}
