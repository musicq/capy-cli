//! Turn an MCP tools/call result into what the model gets, and calls into short lines for the UI.
//!
//! Works on the wire JSON rather than rmcp's types: the content block shapes are fixed by the protocol, and
//! the tests can write them out by hand

use serde_json::Value;

use crate::llm::Image;

/// Keep the model's context sane when a server returns a huge text; bash keeps a similar amount
pub const MAX_TEXT_CHARS: usize = 30_000;
/// Anthropic rejects images over 5 MB; base64 is 4/3 of the size
const MAX_IMAGE_BASE64: usize = 5 * 1024 * 1024 * 4 / 3;
/// What both adapters can send as an image
const IMAGE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

#[derive(Debug, Default, PartialEq)]
pub struct Output {
    pub text: String,
    pub images: Vec<Image>,
    pub is_error: bool,
}

/// Text content as is, images kept for the adapters (which replace them with a note for models without
/// vision), everything else as a one-line summary. Empty content falls back to structuredContent
pub fn convert(result: &Value) -> Output {
    let mut parts = Vec::new();
    let mut images = Vec::new();
    let blocks = result.get("content").and_then(Value::as_array);
    for block in blocks.into_iter().flatten() {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        let str_of = |key: &str| block.get(key).and_then(Value::as_str);
        match kind {
            "text" => parts.push(str_of("text").unwrap_or("").to_string()),
            "image" => {
                let mime = str_of("mimeType").unwrap_or("").to_ascii_lowercase();
                let data = str_of("data").unwrap_or("");
                if !IMAGE_TYPES.contains(&mime.as_str()) {
                    parts.push(format!("[image of type {} not shown]", or_unknown(&mime)));
                } else if data.len() > MAX_IMAGE_BASE64 {
                    parts.push(format!("[{mime} image over 5 MB not shown]"));
                } else if !data.is_empty() {
                    images.push(Image {
                        mime,
                        data: data.to_string(),
                    });
                }
            }
            "audio" => parts.push(format!(
                "[audio ({}) not shown]",
                or_unknown(str_of("mimeType").unwrap_or(""))
            )),
            "resource" => {
                let resource = block.get("resource").unwrap_or(&Value::Null);
                let get = |key: &str| resource.get(key).and_then(Value::as_str);
                let uri = get("uri").unwrap_or("");
                match (get("text"), get("blob")) {
                    (Some(text), _) => parts.push(format!("[resource {uri}]\n{text}")),
                    (None, Some(blob)) => parts.push(format!(
                        "[binary resource {uri} ({}, {} bytes) not shown]",
                        or_unknown(get("mimeType").unwrap_or("")),
                        blob.len() * 3 / 4
                    )),
                    (None, None) => parts.push(format!("[resource {uri}]")),
                }
            }
            "resource_link" => {
                let uri = str_of("uri").unwrap_or("");
                match str_of("name") {
                    Some(name) if !name.is_empty() => {
                        parts.push(format!("[resource link: {name} {uri}]"))
                    }
                    _ => parts.push(format!("[resource link: {uri}]")),
                }
            }
            other => parts.push(format!("[{} content not shown]", or_unknown(other))),
        }
    }
    if parts.is_empty()
        && images.is_empty()
        && let Some(structured) = result.get("structuredContent")
        && !structured.is_null()
    {
        parts.push(structured.to_string());
    }
    Output {
        text: cap(parts.join("\n")),
        images,
        is_error: result.get("isError").and_then(Value::as_bool) == Some(true),
    }
}

fn or_unknown(text: &str) -> &str {
    if text.is_empty() { "unknown" } else { text }
}

/// Keep the start (the end of a listing or document matters less than its beginning) and say what was cut
fn cap(text: String) -> String {
    let total = text.chars().count();
    if total <= MAX_TEXT_CHARS {
        return text;
    }
    let mut out: String = text.chars().take(MAX_TEXT_CHARS).collect();
    out.push_str(&format!(
        "\n... (output cut: showing the first {MAX_TEXT_CHARS} of {total} characters)"
    ));
    out
}

/// The arguments for a tool row: `owner=me repo=capy title=Crash on start`, cut to about 80 characters
pub fn short_args(arguments: &Value) -> String {
    let text = match arguments {
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| match value {
                Value::String(s) => format!("{key}={}", one_line(s)),
                other => format!("{key}={other}"),
            })
            .collect::<Vec<_>>()
            .join(" "),
        // Arguments that weren't valid JSON stay as the raw string
        Value::String(raw) => one_line(raw),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    let short: String = text.chars().take(80).collect();
    if short.len() < text.len() {
        format!("{short} …")
    } else {
        short
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The status after a successful call: how much came back
pub fn summary(text: &str, images: usize) -> String {
    let lines = match text.trim_end().lines().count() {
        0 => None,
        1 => Some("1 line".to_string()),
        n => Some(format!("{n} lines")),
    };
    let images = match images {
        0 => None,
        1 => Some("1 image".to_string()),
        n => Some(format!("{n} images")),
    };
    match (lines, images) {
        (None, None) => "no output".into(),
        (Some(one), None) | (None, Some(one)) => one,
        (Some(lines), Some(images)) => format!("{lines}, {images}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_is_kept_as_is_and_joined() {
        let out = convert(&json!({"content": [
            {"type": "text", "text": "first\n  indented"},
            {"type": "text", "text": "second"},
        ]}));
        assert_eq!(out.text, "first\n  indented\nsecond");
        assert!(out.images.is_empty() && !out.is_error);
    }

    #[test]
    fn images_are_kept_and_unsupported_ones_summarized() {
        let out = convert(&json!({"content": [
            {"type": "text", "text": "chart:"},
            {"type": "image", "data": "iVBOR", "mimeType": "image/png"},
            {"type": "image", "data": "AAAA", "mimeType": "image/svg+xml"},
            {"type": "image", "data": "x".repeat(MAX_IMAGE_BASE64 + 1), "mimeType": "image/jpeg"},
        ]}));
        assert_eq!(
            out.images,
            [Image {
                mime: "image/png".into(),
                data: "iVBOR".into()
            }]
        );
        assert_eq!(
            out.text,
            "chart:\n[image of type image/svg+xml not shown]\n[image/jpeg image over 5 MB not shown]"
        );
    }

    #[test]
    fn other_content_is_summarized() {
        let out = convert(&json!({"content": [
            {"type": "audio", "data": "AAAA", "mimeType": "audio/wav"},
            {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "hello"}},
            {"type": "resource", "resource": {"uri": "file:///b.bin", "blob": "AAAA", "mimeType": "application/zip"}},
            {"type": "resource_link", "uri": "file:///c", "name": "c"},
            {"type": "hologram"},
        ]}));
        assert_eq!(
            out.text,
            "[audio (audio/wav) not shown]\n\
             [resource file:///a.txt]\nhello\n\
             [binary resource file:///b.bin (application/zip, 3 bytes) not shown]\n\
             [resource link: c file:///c]\n\
             [hologram content not shown]"
        );
    }

    #[test]
    fn is_error_and_structured_content() {
        let out = convert(
            &json!({"content": [{"type": "text", "text": "no such repo"}], "isError": true}),
        );
        assert!(out.is_error);
        assert_eq!(out.text, "no such repo");
        let out = convert(&json!({"content": [], "structuredContent": {"n": 1}}));
        assert_eq!(out.text, r#"{"n":1}"#);
        // Text wins over the structured copy many servers send alongside it
        let out = convert(
            &json!({"content": [{"type": "text", "text": "1"}], "structuredContent": {"n": 1}}),
        );
        assert_eq!(out.text, "1");
        assert_eq!(convert(&json!({})), Output::default());
    }

    #[test]
    fn long_text_is_cut_with_a_note() {
        let text = "é".repeat(MAX_TEXT_CHARS + 5);
        let out = convert(&json!({"content": [{"type": "text", "text": text}]}));
        assert!(out.text.starts_with(&"é".repeat(100)));
        assert!(out.text.ends_with(&format!(
            "showing the first {MAX_TEXT_CHARS} of {} characters)",
            MAX_TEXT_CHARS + 5
        )));
    }

    #[test]
    fn args_and_summaries_are_short() {
        assert_eq!(
            short_args(&json!({"owner": "me", "title": "Crash\n on start", "n": 3})),
            "n=3 owner=me title=Crash on start"
        );
        assert_eq!(short_args(&json!({})), "");
        let long = short_args(&json!({"q": "x".repeat(200)}));
        assert!(long.ends_with(" …") && long.chars().count() == 82, "{long}");
        assert_eq!(short_args(&json!("{\"broken")), "{\"broken");

        assert_eq!(summary("", 0), "no output");
        assert_eq!(summary("a\n", 0), "1 line");
        assert_eq!(summary("a\nb", 1), "2 lines, 1 image");
        assert_eq!(summary("", 2), "2 images");
    }
}
