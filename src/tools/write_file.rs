//! write_file: create a file or overwrite it completely. Asks first only when the file is outside the workspace.

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use super::parse_args;
use crate::llm::ToolSpec;
use crate::sandbox::Plan;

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
                "path": {"type": "string", "description": "File path, relative to the workspace root or absolute"},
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

pub async fn run(arguments: &Value, plan: &Plan) -> anyhow::Result<String> {
    let args: Args = parse_args(arguments)?;
    let mut content = args.content.clone();
    // A model writes `\n` and doesn't see that the file has `\r\n`: every line would be a change
    if content.contains('\n') && !content.contains('\r') {
        let (path, plan) = (PathBuf::from(&args.path), plan.clone());
        if tokio::task::spawn_blocking(move || ends_lines_with_crlf(&path, &plan)).await? {
            content = content.replace('\n', "\r\n");
        }
    }
    super::write_file(&args.path, content, plan).await?;
    Ok(format!(
        "Wrote {} lines to {}",
        args.content.lines().count(),
        args.path
    ))
}

/// Whether every line of the file that is there ends with `\r\n`. Not of one that can't be read: writing it says why
fn ends_lines_with_crlf(path: &Path, plan: &Plan) -> bool {
    // Opening a named pipe would wait for a writer, and a device may have no end
    if !path.is_file() {
        return false;
    }
    let Ok(file) = plan.open_file(path) else {
        return false;
    };
    let mut file = BufReader::new(file);
    let mut line = Vec::new();
    let mut found = false;
    loop {
        line.clear();
        match file.read_until(b'\n', &mut line) {
            Ok(_) if line.ends_with(b"\r\n") => found = true,
            // The end of the file, maybe with a last line that has no end
            Ok(_) if !line.ends_with(b"\n") => return found,
            _ => return false,
        }
    }
}

/// Shown to the user before approval: create or overwrite, how many lines, the first few lines
pub fn preview(arguments: &Value) -> String {
    let Ok(args) = parse_args::<Args>(arguments) else {
        return String::new();
    };
    let action = if Path::new(&args.path).exists() {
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

    async fn run(args: &Value) -> anyhow::Result<String> {
        super::run(args, &Plan::none()).await
    }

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

    #[tokio::test]
    async fn a_file_with_crlf_keeps_its_line_ends() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        for (old, new, written) in [
            ("a\r\nb\r\n", "x\ny\n", "x\r\ny\r\n"),
            // The last line needs no end
            ("a\r\nb", "x\ny", "x\r\ny"),
            // Who writes a `\r` gets what is written
            ("a\r\n", "x\r\ny\n", "x\r\ny\n"),
            // In a file with both nothing says which
            ("a\r\nb\n", "x\ny\n", "x\ny\n"),
            ("a\nb\r\n", "x\ny\n", "x\ny\n"),
            ("a\r", "x\n", "x\n"),
            ("", "x\n", "x\n"),
        ] {
            std::fs::write(&path, old).unwrap();
            let out = run(&json!({"path": path, "content": new})).await.unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), written, "{old:?}");
            // As edit_file, it says nothing about them
            let count = new.lines().count();
            assert_eq!(out, format!("Wrote {count} lines to {}", path.display()));
        }
        // Not text, but its lines have ends too
        std::fs::write(&path, b"\xe9\r\n").unwrap();
        run(&json!({"path": path, "content": "x\n"})).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"x\r\n");
    }
}
