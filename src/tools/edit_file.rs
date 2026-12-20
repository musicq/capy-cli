//! edit_file：把文件里的一段文字换成另一段。要用户确认。
//!
//! 用“找原文替换”而不是“按行号替换”：行号在模型读完文件之后可能就变了，
//! 原文对不上会直接报错，不会改错地方。原文必须在文件里只出现一次，除非明确要全部替换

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
        .with_context(|| format!("读不了 {}", args.path))?;
    let (new_text, count) = replace(&text, &args.old_string, &args.new_string, args.replace_all)?;
    tokio::fs::write(&args.path, new_text)
        .await
        .with_context(|| format!("写不了 {}", args.path))?;
    Ok(format!("Edited {} ({count} replacement(s))", args.path))
}

/// 纯字符串部分单独拿出来，方便测试
fn replace(text: &str, old: &str, new: &str, all: bool) -> anyhow::Result<(String, usize)> {
    if old.is_empty() {
        bail!("old_string 不能是空的");
    }
    let count = text.matches(old).count();
    match count {
        0 => bail!("文件里找不到 old_string。先用 read_file 看看现在的内容，注意缩进和空格"),
        1 => Ok((text.replacen(old, new, 1), 1)),
        _ if all => Ok((text.replace(old, new), count)),
        _ => bail!(
            "old_string 在文件里出现了 {count} 次。多带几行上下文让它唯一，\
             或者设置 replace_all: true 全部替换"
        ),
    }
}

/// 确认前给用户看：删掉哪些行、加上哪些行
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
        out.push_str("（全部替换）\n");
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
