//! glob: find files by path without reading their contents.

use std::time::SystemTime;

use anyhow::Context as _;
use ignore::overrides::OverrideBuilder;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{empty_listing, listing_walk, parse_args, with_skipped};
use crate::llm::ToolSpec;
use crate::sandbox::Plan;

const MAX_FILES: usize = 200;
pub(super) const EMPTY: &str = "No files found.";

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "glob".to_string(),
        description: format!(
            "Find files by glob pattern, newest modification time first. \
             Use *.toml for the top level and **/*.toml for any depth. \
             Set hidden: true to include hidden files. Always skips .git and entries ignored by .gitignore. \
             Returns at most {MAX_FILES} file paths."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Glob relative to the search directory, e.g. \"src/**/*.rs\" or \"*.toml\""},
                "path": {"type": "string", "description": "Directory to search. Default: the workspace root"},
                "hidden": {"type": "boolean", "description": "Include hidden files and directories. Default false"},
            },
            "required": ["pattern"],
        }),
    }
}

#[derive(Deserialize)]
struct Args {
    pattern: String,
    path: Option<String>,
    #[serde(default)]
    hidden: bool,
}

pub async fn run(arguments: &Value, plan: &Plan) -> anyhow::Result<String> {
    let args: Args = parse_args(arguments)?;
    let plan = plan.clone();
    tokio::task::spawn_blocking(move || search(&args, &plan)).await?
}

fn search(args: &Args, plan: &Plan) -> anyhow::Result<String> {
    let root = args.path.as_deref().unwrap_or(super::WORKSPACE_DIR);
    let mut walker = listing_walk(root, args.hidden, plan)?;
    // A leading slash anchors even a bare basename and makes leading ! and # literal.
    let pattern = args
        .pattern
        .strip_prefix("./")
        .unwrap_or(&args.pattern)
        .trim_start_matches('/');
    let matcher = OverrideBuilder::new(root)
        .add(&format!("/{pattern}"))
        .context("invalid glob")?
        .build()?;
    if !pattern.contains('/') && pattern != "**" {
        walker.max_depth(Some(1));
    }
    let mut files = Vec::new();
    let mut skipped = 0;
    // A walker override would let matching files bypass .gitignore and hidden-file filtering.
    for entry in walker.build() {
        let Ok(entry) = entry else {
            skipped += 1;
            continue;
        };
        if entry.depth() == 0 || !matcher.matched(entry.path(), false).is_whitelist() {
            continue;
        }
        // Stat the target without following directory links during the walk.
        let Ok(metadata) = std::fs::metadata(entry.path()) else {
            skipped += 1;
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            skipped += 1;
            continue;
        };
        files.push((modified, entry.path().display().to_string()));
    }
    Ok(with_skipped(format_files(files, args.hidden), skipped))
}

/// Break ties by path so files with identical timestamps always appear in the same order.
fn format_files(mut files: Vec<(SystemTime, String)>, hidden: bool) -> String {
    if files.is_empty() {
        return empty_listing(EMPTY, hidden);
    }
    files.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut out = String::new();
    for (_, path) in files.iter().take(MAX_FILES) {
        out.push_str(path);
        out.push('\n');
    }
    if files.len() > MAX_FILES {
        out.push_str(&format!(
            "... (showing {MAX_FILES} of {} files; narrow the pattern or path)\n",
            files.len()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    async fn run(args: &Value) -> anyhow::Result<String> {
        super::run(args, &Plan::none()).await
    }

    #[test]
    fn newest_first_then_by_path() {
        assert!(format_files(vec![], false).contains("hidden: true"));
        assert!(!format_files(vec![], true).contains("hidden: true"));
        let files = vec![
            (UNIX_EPOCH, "b".into()),
            (UNIX_EPOCH + Duration::from_secs(1), "c".into()),
            (UNIX_EPOCH, "a".into()),
        ];
        assert_eq!(format_files(files, false), "c\na\nb\n");
    }

    #[test]
    fn keeps_newest_even_when_found_last() {
        let mut files = vec![(UNIX_EPOCH, "old".into()); MAX_FILES];
        let full = format_files(files.clone(), false);
        assert_eq!(full, "old\n".repeat(MAX_FILES));
        assert_eq!(
            crate::tools::summarize_search("glob", &with_skipped(full, 1)),
            "200 files"
        );
        files.push((UNIX_EPOCH + Duration::from_secs(1), "recent".into()));
        let out = format_files(files, false);
        assert!(out.starts_with("recent\n"));
        assert_eq!(out.lines().count(), MAX_FILES + 1);
        assert!(out.ends_with("... (showing 200 of 201 files; narrow the pattern or path)\n"));
        assert_eq!(
            crate::tools::summarize_search("glob", &with_skipped(out, 2)),
            "200+ files"
        );
    }

    #[tokio::test]
    async fn matches_relative_to_base_but_keeps_it_in_output() {
        let out = run(&json!({"pattern": "tools/*.rs", "path": "src"}))
            .await
            .unwrap();
        assert!(out.lines().any(|line| line == "src/tools/glob.rs"));
        assert!(out.lines().all(|line| line.starts_with("src/tools/")));
    }
}
