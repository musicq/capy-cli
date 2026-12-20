//! write_file：新建或整个覆盖一个文件。要用户确认。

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
            .with_context(|| format!("建不了目录 {}", parent.display()))?;
    }
    tokio::fs::write(&args.path, &args.content)
        .await
        .with_context(|| format!("写不了 {}", args.path))?;
    Ok(format!(
        "Wrote {} lines to {}",
        args.content.lines().count(),
        args.path
    ))
}

/// 确认前给用户看：新建还是覆盖、多少行、开头几行
pub fn preview(arguments: &Value) -> String {
    let Ok(args) = parse_args::<Args>(arguments) else {
        return String::new();
    };
    let action = if std::path::Path::new(&args.path).exists() {
        "覆盖"
    } else {
        "新建"
    };
    let lines: Vec<&str> = args.content.lines().collect();
    let mut out = format!("{action}文件，{} 行", lines.len());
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
        let dir = std::env::temp_dir().join(format!("wren-write-{}", std::process::id()));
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
