//! grep：在文件里按正则搜索，跳过 .gitignore 忽略的文件。
//!
//! 用 ripgrep 作者写的两个 crate：ignore 负责遍历目录（认 .gitignore、跳过隐藏文件），
//! regex 负责匹配。遍历和读文件是同步的，放到 spawn_blocking 里跑，不卡住 tokio 的线程

use anyhow::Context as _;
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse_args;
use crate::llm::ToolSpec;

/// 最多返回多少条匹配，太多了模型也看不过来
const MAX_MATCHES: usize = 200;
/// 一行最多显示多少字符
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
                "path": {"type": "string", "description": "File or directory to search. Default: the working directory"},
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

pub async fn run(arguments: &Value) -> anyhow::Result<String> {
    let args: Args = parse_args(arguments)?;
    // spawn_blocking 把同步的活交给专门跑阻塞任务的线程池，await 等它干完
    tokio::task::spawn_blocking(move || search(&args)).await?
}

fn search(args: &Args) -> anyhow::Result<String> {
    let regex = RegexBuilder::new(&args.pattern)
        .case_insensitive(args.ignore_case)
        .build()
        .context("正则写得不对")?;
    let root = args.path.as_deref().unwrap_or(".");
    let mut walker = WalkBuilder::new(root);
    if let Some(glob) = &args.glob {
        let overrides = OverrideBuilder::new(root)
            .add(glob)
            .context("glob 写得不对")?
            .build()?;
        walker.overrides(overrides);
    }

    let mut out = String::new();
    let mut count = 0;
    for entry in walker.build() {
        let entry = entry?;
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        // 读不出 UTF-8 文本的（图片、二进制）直接跳过
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        for (i, line) in text.lines().enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            if count == MAX_MATCHES {
                out.push_str(&format!(
                    "... (stopped at {MAX_MATCHES} matches; narrow the pattern or path)\n"
                ));
                return Ok(out);
            }
            let line: String = line.chars().take(MAX_LINE_CHARS).collect();
            out.push_str(&format!("{}:{}: {line}\n", entry.path().display(), i + 1));
            count += 1;
        }
    }
    if count == 0 {
        out.push_str("No matches.");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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
