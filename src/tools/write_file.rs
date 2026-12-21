//! write_file: create a file or overwrite it completely. Asks first only when the file is outside the project.

use anyhow::Context as _;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse_args;
use crate::llm::ToolSpec;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "write_file".to_string(),
        description: "Create a file, or overwrite an existing one with new content. \
                      Missing parent directories are created. To change part of an existing \
                      file, use edit_file instead."
            .to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the working directory or absolute"},
                "content": {"type": "string", "description": "The full content of the file"},
            },
            "required": ["path", "content"],
        }),
    }
}

#[derive(Deserialize)]
struct Args {
    path: String,
    content: String,
}

pub async fn run(arguments: &Value) -> anyhow::Result<String> {
    let args: Args = parse_args(arguments)?;
    if let Some(parent) = std::path::Path::new(&args.path).parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("cannot create directory {}", parent.display()))?;
    }
    tokio::fs::write(&args.path, &args.content)
        .await
        .with_context(|| format!("cannot write {}", args.path))?;
    Ok(format!(
        "Wrote {} lines to {}",
        args.content.lines().count(),
        args.path
    ))
}

/// Shown to the user before approval: create or overwrite, how many lines, the first few lines
pub fn preview(arguments: &Value) -> String {
    let Ok(args) = parse_args::<Args>(arguments) else {
        return String::new();
    };
    let action = if std::path::Path::new(&args.path).exists() {
        "Overwrite"
    } else {
        "Create"
    };
    let lines: Vec<&str> = args.content.lines().collect();
    let mut out = format!("{action} file, {} lines", lines.len());
    for line in lines.iter().take(super::PREVIEW_LINES) {
        out.push_str(&format!("\n+ {line}"));
    }
    if lines.len() > super::PREVIEW_LINES {
        out.push_str("\n…");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn writes_and_creates_dirs() {
        let dir = std::env::temp_dir().join(format!("capy-write-{}", std::process::id()));
        let path = dir.join("a/b.txt");
        let path = path.to_str().unwrap();
        let out = run(&json!({"path": path, "content": "x\ny\n"}))
            .await
            .unwrap();
        assert_eq!(out, format!("Wrote 2 lines to {path}"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "x\ny\n");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
