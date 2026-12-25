//! ls: show one directory level without requiring a shell command.

use serde::Deserialize;
use serde_json::{Value, json};

use super::{empty_listing, listing_walk, parse_args, with_skipped};
use crate::llm::ToolSpec;
use crate::sandbox::Plan;

const MAX_ENTRIES: usize = 500;
pub(super) const EMPTY: &str = "No entries found.";

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "ls".to_string(),
        description: format!(
            "List one directory level by name, with / after directories. \
             Set hidden: true to include hidden entries. Always skips .git and entries ignored by .gitignore. \
             Returns at most {MAX_ENTRIES} entries."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Directory to list. Default: the workspace root"},
                "hidden": {"type": "boolean", "description": "Include hidden entries. Default false"},
            },
            "required": [],
        }),
    }
}

#[derive(Deserialize)]
struct Args {
    path: Option<String>,
    #[serde(default)]
    hidden: bool,
}

pub async fn run(arguments: &Value, plan: &Plan) -> anyhow::Result<String> {
    let args: Args = parse_args(arguments)?;
    let plan = plan.clone();
    tokio::task::spawn_blocking(move || list(&args, &plan)).await?
}

fn list(args: &Args, plan: &Plan) -> anyhow::Result<String> {
    let root = args.path.as_deref().unwrap_or(super::WORKSPACE_DIR);
    let mut walker = listing_walk(root, args.hidden, plan)?;
    let mut entries = Vec::new();
    let mut skipped = 0;
    for entry in walker.max_depth(Some(1)).build() {
        let Ok(entry) = entry else {
            skipped += 1;
            continue;
        };
        if entry.depth() == 0 {
            continue;
        }
        // Follow a link only to decide whether to print a slash.
        let Ok(metadata) = std::fs::metadata(entry.path()) else {
            skipped += 1;
            continue;
        };
        entries.push((entry.path().display().to_string(), metadata.is_dir()));
    }
    Ok(with_skipped(format_entries(entries, args.hidden), skipped))
}

/// Sort before adding slashes so a directory like src comes before src.rs.
fn format_entries(mut entries: Vec<(String, bool)>, hidden: bool) -> String {
    if entries.is_empty() {
        return empty_listing(EMPTY, hidden);
    }
    entries.sort_unstable();
    let mut out = String::new();
    for (path, is_dir) in entries.iter().take(MAX_ENTRIES) {
        out.push_str(path);
        if *is_dir {
            out.push('/');
        }
        out.push('\n');
    }
    if entries.len() > MAX_ENTRIES {
        out.push_str(&format!(
            "... (showing {MAX_ENTRIES} of {} entries)\n",
            entries.len()
        ));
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
    fn sorts_by_name_and_marks_directories() {
        assert!(format_entries(vec![], false).contains("hidden: true"));
        assert!(!format_entries(vec![], true).contains("hidden: true"));
        let entries = vec![
            ("src.rs".into(), false),
            ("src".into(), true),
            ("a".into(), false),
        ];
        assert_eq!(format_entries(entries, false), "a\nsrc/\nsrc.rs\n");
    }

    #[test]
    fn truncates_only_when_needed() {
        let mut entries = vec![("b".into(), false); MAX_ENTRIES];
        let full = format_entries(entries.clone(), false);
        assert_eq!(full, "b\n".repeat(MAX_ENTRIES));
        assert_eq!(
            crate::tools::summarize_search("ls", &with_skipped(full, 1)),
            "500 entries"
        );
        entries.push(("a".into(), true));
        let out = format_entries(entries, false);
        assert!(out.starts_with("a/\n"));
        assert_eq!(out.lines().count(), MAX_ENTRIES + 1);
        assert!(out.ends_with("... (showing 500 of 501 entries)\n"));
        assert_eq!(
            crate::tools::summarize_search("ls", &with_skipped(out, 1)),
            "500+ entries"
        );
    }

    #[tokio::test]
    async fn requires_a_directory() {
        let err = run(&json!({"path": "Cargo.toml"})).await.unwrap_err();
        assert!(err.to_string().contains("not a directory"));
        let err = run(&json!({"path": "no/such/dir"})).await.unwrap_err();
        assert!(err.to_string().contains("no/such/dir"));
    }
}
