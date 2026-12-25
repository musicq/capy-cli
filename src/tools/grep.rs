//! grep: search files with a regex, skipping files ignored by .gitignore.
//!
//! Uses two crates by the author of ripgrep: ignore walks the directories (honours .gitignore, skips hidden files),
//! regex does the matching. Walking and reading are synchronous, so they run in spawn_blocking and don't block tokio's threads

use anyhow::Context as _;
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{check_open, check_readable_directory, only_open, parse_args, with_skipped};
use crate::llm::ToolSpec;
use crate::sandbox::Plan;

/// Return at most this many matches; the model can't take in more anyway
const MAX_MATCHES: usize = 200;
/// Show at most this many characters of a line
const MAX_LINE_CHARS: usize = 300;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "grep".to_string(),
        description: format!(
            "Search file contents with a regular expression (Rust regex syntax). \
             Skips files ignored by .gitignore and hidden files. Returns `path:line: text` \
             for each match, at most {MAX_MATCHES} matches."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Regular expression to search for"},
                "path": {"type": "string", "description": "File or directory to search. Default: the workspace root"},
                "glob": {"type": "string", "description": "Only search files matching this glob, e.g. \"*.rs\""},
                "ignore_case": {"type": "boolean", "description": "Case-insensitive search. Default false"},
            },
            "required": ["pattern"],
        }),
    }
}

#[derive(Deserialize)]
struct Args {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    #[serde(default)]
    ignore_case: bool,
}

pub async fn run(arguments: &Value, plan: &Plan) -> anyhow::Result<String> {
    let args: Args = parse_args(arguments)?;
    // spawn_blocking hands synchronous work to a thread pool meant for blocking tasks; await waits for it to finish
    let plan = plan.clone();
    tokio::task::spawn_blocking(move || search(&args, &plan)).await?
}

fn search(args: &Args, plan: &Plan) -> anyhow::Result<String> {
    let regex = RegexBuilder::new(&args.pattern)
        .case_insensitive(args.ignore_case)
        .build()
        .context("invalid regex")?;
    let root = args.path.as_deref().unwrap_or(super::WORKSPACE_DIR);
    let real = check_open(root, plan)?;
    let metadata = std::fs::metadata(root).with_context(|| format!("cannot access {root}"))?;
    if metadata.is_dir() {
        check_readable_directory(root)?;
    }
    let mut walker = WalkBuilder::new(root);
    if let Some(glob) = &args.glob {
        let overrides = OverrideBuilder::new(root)
            .add(glob)
            .context("invalid glob")?
            .build()?;
        walker.overrides(overrides);
    }

    only_open(&mut walker, root, real, plan, |_| true);

    let mut out = String::new();
    let mut count = 0;
    let mut skipped = 0;
    'walk: for entry in walker.build() {
        let Ok(entry) = entry else {
            skipped += 1;
            continue;
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        // Files that aren't UTF-8 text (images, binaries) are skipped
        let text = match plan.read_text(entry.path()) {
            Ok(text) => text,
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::InvalidData) =>
            {
                continue;
            }
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        for (i, line) in text.lines().enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            if count == MAX_MATCHES {
                out.push_str(&format!(
                    "... (stopped at {MAX_MATCHES} matches; narrow the pattern or path)\n"
                ));
                break 'walk;
            }
            let line: String = line.chars().take(MAX_LINE_CHARS).collect();
            out.push_str(&format!("{}:{}: {line}\n", entry.path().display(), i + 1));
            count += 1;
        }
    }
    if count == 0 {
        out.push_str("No matches.");
    }
    Ok(with_skipped(out, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(args: &Value) -> anyhow::Result<String> {
        super::run(args, &Plan::none()).await
    }

    #[tokio::test]
    async fn finds_itself() {
        let out = run(&json!({"pattern": "fn finds_itself", "path": "src", "glob": "*.rs"}))
            .await
            .unwrap();
        assert!(out.contains("src/tools/grep.rs:"), "{out}");
        let out = run(&json!({"pattern": "zzz_not_here_\\d{9}", "glob": "*.md"}))
            .await
            .unwrap();
        assert_eq!(out, "No matches.");
    }
}
