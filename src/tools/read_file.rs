//! read_file: read a text file and return it with line numbers.

use serde::Deserialize;
use serde_json::{Value, json};

use super::parse_args;
use crate::llm::ToolSpec;
use crate::sandbox::Plan;

/// Return at most this many lines at once; for longer files the model reads in chunks with offset
const MAX_LINES: usize = 2000;
/// At most this many characters per line, so a minified js file can't send megabytes in one line
const MAX_LINE_CHARS: usize = 2000;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "read_file".to_string(),
        description: format!(
            "Read a text file. Returns the content with line numbers (`<number>\\t<line>`); \
             the numbers are not part of the file. At most {MAX_LINES} lines per call: \
             use offset and limit to read long files in parts."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path, relative to the workspace root or absolute"},
                "offset": {"type": "integer", "description": "First line to read, starting at 1. Default 1"},
                "limit": {"type": "integer", "description": "How many lines to read"},
            },
            "required": ["path"],
        }),
    }
}

/// Arguments. The model may leave out the Option fields
#[derive(Deserialize)]
struct Args {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

pub async fn run(arguments: &Value, plan: &Plan) -> anyhow::Result<String> {
    let args: Args = parse_args(arguments)?;
    let text = super::read_text(&args.path, plan)
        .await
        .map_err(|e| super::unless_closed(e, || format!("cannot read {}", args.path)))?;
    Ok(number_lines(&text, args.offset, args.limit))
}

/// Take the lines [offset, offset + limit) and prefix each with its line number
fn number_lines(text: &str, offset: Option<usize>, limit: Option<usize>) -> String {
    let start = offset.unwrap_or(1).max(1);
    let limit = limit.unwrap_or(MAX_LINES).min(MAX_LINES);
    let total = text.lines().count();
    if total == 0 {
        return "(empty file)".to_string();
    }

    let mut out = String::new();
    for (i, line) in text.lines().enumerate().skip(start - 1).take(limit) {
        let line: String = line.chars().take(MAX_LINE_CHARS).collect();
        out.push_str(&format!("{}\t{line}\n", i + 1));
    }
    let end = (start - 1 + limit).min(total);
    if end < total {
        out.push_str(&format!(
            "... (showing lines {start}-{end} of {total}; use offset to read more)\n"
        ));
    }
    if start > total {
        out = format!("(file has only {total} lines)");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(args: &Value) -> anyhow::Result<String> {
        super::run(args, &Plan::none()).await
    }

    #[test]
    fn numbers_and_slices() {
        let text = "a\nb\nc\n";
        assert_eq!(number_lines(text, None, None), "1\ta\n2\tb\n3\tc\n");
        assert_eq!(
            number_lines(text, Some(2), Some(1)),
            "2\tb\n... (showing lines 2-2 of 3; use offset to read more)\n"
        );
        assert_eq!(number_lines(text, Some(9), None), "(file has only 3 lines)");
    }

    #[tokio::test]
    async fn missing_file_is_an_error() {
        let err = run(&json!({"path": "no/such/file"})).await.unwrap_err();
        assert!(format!("{err:#}").contains("No such file"));
        let err = run(&json!({"file": "x"})).await.unwrap_err();
        assert!(format!("{err:#}").contains("path"));
    }
}
