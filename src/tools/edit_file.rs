//! edit_file: replace one or more pieces of text in an existing file. Asks first only when the file is outside the workspace.
//!
//! It matches exact text rather than line numbers: line numbers shift as edits happen, while text
//! that no longer matches fails loudly instead of editing the wrong place. Every edit in a call is
//! matched against the original file and applied all-or-nothing, so a broken edit never leaves a
//! half-edited file behind. Only line ends are not compared: a model writes `\n` and doesn't see that a file has `\r\n`,
//! which the edited lines then get too.

use std::borrow::Cow;
use std::io::ErrorKind;

use anyhow::{anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::parse_args;
use crate::llm::ToolSpec;
use crate::sandbox::Plan;

/// Cap reported line numbers / ranges so large matches don't flood the model's context
const MAX_REPORTED_RANGES: usize = 10;
/// Cap aggregated errors per call so one bad batch stays readable
const MAX_REPORTED_ERRORS: usize = 10;
/// Cap the actual-line snippet shown in whitespace-mismatch hints
const MAX_HINT_SNIPPET_CHARS: usize = 120;
/// Show at most this many edits in the compact 12-line approval preview
const MAX_PREVIEW_EDITS: usize = 3;
/// Generous per-side line cap for the scrollable expanded detail view
const DETAIL_MAX_LINES: usize = 40;

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "edit_file".to_string(),
        description: "Replace one or more pieces of text in an existing file. Every entry in `edits` \
                      is matched against the original file (not sequentially), so later edits do not \
                      see earlier edits' changes. Each `old_string` must match the file verbatim—including \
                      indentation and without the `<number>\\t` prefixes from `read_file`—and must occur \
                      exactly once unless `replace_all` is true. Matched regions must not overlap; merge \
                      nearby or same-block changes into a single edit instead of sending overlapping edits. \
                      If any edit fails, the file is left unchanged. Read the file before editing it."
            .to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "File path, relative to the workspace root or absolute",
                },
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "description": "One or more replacements, all matched against the original file. Edits must not overlap; merge changes to the same or adjacent lines into one edit.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_string": {
                                "type": "string",
                                "description": "Exact text to find in the original file (including indentation, without read_file line-number prefixes)",
                            },
                            "new_string": {
                                "type": "string",
                                "description": "Text to put in its place (empty string deletes the matched text)",
                            },
                            "replace_all": {
                                "type": "boolean",
                                "description": "Replace every occurrence of old_string in the file. Default false",
                            },
                        },
                        "required": ["old_string", "new_string"],
                    },
                },
            },
            "required": ["path", "edits"],
        }),
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Edit {
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Debug)]
struct Args {
    path: String,
    edits: Vec<Edit>,
}

/// Raw JSON shape before normalizing the legacy single-edit form into `edits`.
#[derive(Deserialize)]
struct RawArgs {
    path: String,
    edits: Option<Vec<Edit>>,
    old_string: Option<String>,
    new_string: Option<String>,
    replace_all: Option<bool>,
}

/// One resolved replacement in the original file's byte coordinates.
struct Span<'a> {
    edit_index: usize,
    start: usize,
    end: usize,
    new_string: Cow<'a, str>,
}

/// The file with `\n` at every line's end, as a model writes text: it doesn't see that the file has `\r\n`
struct Flat<'a> {
    text: Cow<'a, str>,
    /// Where a `\r` was left out: positions in `text`, ascending
    returns: Vec<usize>,
}

impl<'a> Flat<'a> {
    fn new(original: &'a str) -> Self {
        let mut returns = Vec::new();
        let mut parts = original.split("\r\n");
        let mut text = parts.next().unwrap_or_default().to_string();
        for part in parts {
            returns.push(text.len());
            text.push('\n');
            text.push_str(part);
        }
        let text = match returns.is_empty() {
            true => Cow::Borrowed(original),
            false => Cow::Owned(text),
        };
        Self { text, returns }
    }

    /// The same place in the file. That of a line's end is before its `\r`
    fn in_file(&self, position: usize) -> usize {
        position + self.returns.partition_point(|&r| r < position)
    }
}

/// `new` with the line ends that `original` has at `start..end`, which it replaces: the first line gets the end of the
/// first line there, and so on. A file whose lines end in both ways stays as it is around the edit
fn with_line_ends_of<'a>(original: &str, start: usize, end: usize, new: &'a str) -> Cow<'a, str> {
    if !new.contains('\n') || !original.contains("\r\n") {
        return Cow::Borrowed(new);
    }
    let end_at = |newline: usize| match original[..newline].ends_with('\r') {
        true => "\r\n",
        false => "\n",
    };
    // Within one line: as that line ends, and the last one of a file like the one before
    let nearest = original[end..].find('\n').map(|n| end + n);
    let nearest = nearest.or_else(|| original[..start].rfind('\n'));
    let mut line_end = nearest.map_or("\n", end_at);
    let mut replaced = original[start..end].match_indices('\n');
    let mut parts = new.split('\n');
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        if let Some((newline, _)) = replaced.next() {
            line_end = end_at(start + newline);
        }
        out.push_str(line_end);
        out.push_str(part);
    }
    Cow::Owned(out)
}

#[derive(Debug)]
struct EditOutcome {
    new_content: String,
    replacement_count: usize,
    /// Sorted, merged 1-based inclusive line ranges in `new_content`
    changed_lines: Vec<(usize, usize)>,
}

/// Parse arguments, accepting the flat single-edit shape only when `edits` is omitted so models
/// with Claude Code priors don't waste a turn, while rejecting ambiguous mixed calls loudly.
fn parse_edit_args(arguments: &Value) -> anyhow::Result<Args> {
    let raw: RawArgs = parse_args(arguments)?;
    let has_legacy =
        raw.old_string.is_some() || raw.new_string.is_some() || raw.replace_all.is_some();
    match (raw.edits, has_legacy) {
        (Some(_), true) => {
            bail!("pass either edits or top-level old_string/new_string, not both.")
        }
        (Some(edits), false) => {
            if edits.is_empty() {
                bail!("edits must contain at least one edit.");
            }
            Ok(Args {
                path: raw.path,
                edits,
            })
        }
        (None, _) => match (raw.old_string, raw.new_string) {
            (Some(old_string), Some(new_string)) => Ok(Args {
                path: raw.path,
                edits: vec![Edit {
                    old_string,
                    new_string,
                    replace_all: raw.replace_all.unwrap_or(false),
                }],
            }),
            _ => bail!("wrong argument format: missing field `edits`"),
        },
    }
}

/// How many edits this call carries, for `tools::describe`.
pub fn edit_count(arguments: &Value) -> Option<usize> {
    parse_edit_args(arguments).ok().map(|args| args.edits.len())
}

/// Dry-run before asking the user for approval: validates arguments and matches against the
/// current file on disk without writing.
pub async fn check(arguments: &Value, plan: &Plan) -> anyhow::Result<()> {
    prepare(arguments, plan).await?;
    Ok(())
}

pub async fn run(arguments: &Value, plan: &Plan) -> anyhow::Result<String> {
    let (args, outcome) = prepare(arguments, plan).await?;
    super::write_file(&args.path, outcome.new_content.clone(), plan).await?;
    Ok(format_success(&args.path, &outcome))
}

/// Shared by `check` and `run` so pre-approval validation produces the exact same errors as execution.
async fn prepare(arguments: &Value, plan: &Plan) -> anyhow::Result<(Args, EditOutcome)> {
    let args = parse_edit_args(arguments)?;
    let text = read_file_text(&args.path, plan).await?;
    let outcome = apply_edits(&text, &args.edits, &args.path)?;
    Ok((args, outcome))
}

async fn read_file_text(path: &str, plan: &Plan) -> anyhow::Result<String> {
    let error = match super::read_text(path, plan).await {
        Ok(text) => return Ok(text),
        Err(error) => error,
    };
    match error.downcast_ref::<std::io::Error>().map(|e| e.kind()) {
        Some(ErrorKind::NotFound) => {
            bail!("file not found: {path}. Check the path, or use write_file to create a new file.")
        }
        Some(ErrorKind::InvalidData) => {
            bail!(
                "cannot edit {path}: file is not valid UTF-8 (may be binary or another encoding)."
            )
        }
        Some(_) => bail!("cannot read {path}: {error}"),
        None => Err(error),
    }
}

/// Pure edit engine, split out so all matching, overlap, and error-hint rules are easy to unit-test.
fn apply_edits(original: &str, edits: &[Edit], path: &str) -> anyhow::Result<EditOutcome> {
    if edits.is_empty() {
        bail!("edits must contain at least one edit.");
    }

    let mut errors = Vec::new();
    let mut spans = Vec::new();
    let flat = Flat::new(original);

    for (i, edit) in edits.iter().enumerate() {
        let prefix = edit_prefix(i, edits.len());
        if edit.old_string.is_empty() {
            errors.push(format!("{prefix}old_string must not be empty."));
            continue;
        }
        if edit.old_string == edit.new_string {
            errors.push(format!(
                "{prefix}old_string and new_string are identical (no change)."
            ));
            continue;
        }

        // Who writes a `\r` means it: to change a file's line ends, for example
        let is_literal = edit.old_string.contains('\r') || edit.new_string.contains('\r');
        let text = if is_literal { original } else { &flat.text };
        let matches: Vec<(usize, &str)> = text.match_indices(&edit.old_string).collect();
        if matches.is_empty() {
            errors.push(not_found_error(&prefix, &flat.text, &edit.old_string, path));
        } else if matches.len() > 1 && !edit.replace_all {
            let mut lines: Vec<usize> =
                matches.iter().map(|(pos, _)| line_of(text, *pos)).collect();
            // `match_indices` yields matches in ascending byte order, so `lines` is already sorted.
            lines.dedup();
            let line_word = if lines.len() == 1 { "line" } else { "lines" };
            errors.push(format!(
                "{prefix}old_string matches {} times in {path} ({line_word} {}). \
                 Include more surrounding lines to make it unique, or set replace_all: true to replace all occurrences.",
                matches.len(),
                format_line_list(&lines),
            ));
        } else {
            for (pos, matched) in matches {
                let end = pos + matched.len();
                let (start, end, new_string) = match is_literal {
                    true => (pos, end, Cow::Borrowed(edit.new_string.as_str())),
                    false => {
                        let (start, end) = (flat.in_file(pos), flat.in_file(end));
                        let new = with_line_ends_of(original, start, end, &edit.new_string);
                        (start, end, new)
                    }
                };
                spans.push(Span {
                    edit_index: i,
                    start,
                    end,
                    new_string,
                });
            }
        }
    }

    if !errors.is_empty() {
        return Err(format_errors(path, &errors));
    }

    // Sort by byte offset so order in `edits` doesn't matter and adjacent spans can be checked in one pass.
    spans.sort_by_key(|span| (span.start, span.end));
    let mut overlaps = Vec::new();
    for pair in spans.windows(2) {
        let (prev, curr) = (&pair[0], &pair[1]);
        // Strictly `>`: touching spans (`prev.end == curr.start`) are disjoint and allowed.
        if prev.end > curr.start {
            let a = prev.edit_index.min(curr.edit_index);
            let b = prev.edit_index.max(curr.edit_index);
            let start_line = line_of(original, curr.start);
            let overlap_end = prev.end.min(curr.end);
            let end_line = end_line_of(original, overlap_end).max(start_line);
            let loc = format_line_span(start_line, end_line);
            overlaps.push(format!(
                "edits[{a}] and edits[{b}] overlap in {path} (around {loc}). \
                 Merge them into one edit or target disjoint regions."
            ));
        }
    }
    if !overlaps.is_empty() {
        return Err(format_errors(path, &overlaps));
    }

    // Single forward-pass splice: O(file + new text) and tracks post-edit line ranges at the same time.
    let mut new_content = String::with_capacity(original.len());
    let mut cursor = 0;
    let mut current_line = 1usize;
    let mut changed_lines = Vec::new();

    for span in &spans {
        let unchanged = &original[cursor..span.start];
        new_content.push_str(unchanged);
        current_line += count_newlines(unchanged);

        let start_line = current_line;
        // Strip a single trailing newline when computing end_line so replacing `"foo\n"` with `"bar\n"`
        // on line 5 reports line 5, not lines 5-6.
        let inner = span
            .new_string
            .strip_suffix('\n')
            .unwrap_or(&span.new_string);
        let end_line = start_line + count_newlines(inner);
        push_merged_range(&mut changed_lines, (start_line, end_line));

        new_content.push_str(&span.new_string);
        current_line += count_newlines(&span.new_string);
        cursor = span.end;
    }
    new_content.push_str(&original[cursor..]);

    Ok(EditOutcome {
        new_content,
        replacement_count: spans.len(),
        changed_lines,
    })
}

fn edit_prefix(index: usize, total: usize) -> String {
    if total == 1 {
        String::new()
    } else {
        format!("edits[{index}]: ")
    }
}

fn format_errors(path: &str, errors: &[String]) -> anyhow::Error {
    if errors.len() == 1 {
        return anyhow!("{}", errors[0]);
    }
    let mut out = format!(
        "{} edits failed in {path} (no changes written):",
        errors.len()
    );
    for err in errors.iter().take(MAX_REPORTED_ERRORS) {
        out.push_str("\n- ");
        out.push_str(err);
    }
    if errors.len() > MAX_REPORTED_ERRORS {
        out.push_str(&format!(
            "\n- ... and {} more",
            errors.len() - MAX_REPORTED_ERRORS
        ));
    }
    anyhow!(out)
}

/// Only runs on the error path: checks the most common ways an LLM's `old_string` misses the file. `original` has `\n` at
/// every line's end.
fn not_found_error(prefix: &str, original: &str, old: &str, path: &str) -> String {
    if original.is_empty() {
        return format!(
            "{prefix}old_string was not found in {path} (file is empty; use write_file to populate it)."
        );
    }

    if let Some((sample, stripped)) = detect_line_number_prefixes(old) {
        let shown = sample.replace('\t', r"\t");
        if !stripped.is_empty()
            && let Some(pos) = original.find(&*Flat::new(&stripped).text)
        {
            let line = line_of(original, pos);
            return format!(
                "{prefix}old_string was not found in {path}. Hint: old_string appears to include \
                 read_file line-number prefixes (e.g. \"{shown}\"); removing them matches at line {line}. \
                 Omit line numbers from old_string."
            );
        }
        return format!(
            "{prefix}old_string was not found in {path}. Hint: old_string appears to include \
             read_file line-number prefixes (e.g. \"{shown}\"). Omit line numbers from old_string."
        );
    }

    match find_trimmed_line_match(original, old) {
        Some(NearMiss::LineEnds { start, end }) => {
            let loc = format_line_span(start, end);
            return format!(
                "{prefix}old_string was not found in {path}. Hint: it matches at {loc} except for the \
                 line ends. Write \\n in old_string and new_string: edit_file keeps the file's own line ends."
            );
        }
        Some(NearMiss::TrailingNewline { start, end }) => {
            let loc = format_line_span(start, end);
            return format!(
                "{prefix}old_string was not found in {path}. Hint: old_string matches at {loc} \
                 and differs from {path} only in a trailing newline at the end of the file. \
                 Remove the trailing newline from old_string."
            );
        }
        Some(NearMiss::Whitespace {
            start,
            end,
            diff_line,
            snippet,
        }) => {
            let loc = format_line_span(start, end);
            return format!(
                "{prefix}old_string was not found in {path}. Hint: found a match ignoring \
                 indentation/whitespace at {loc} (actual line {diff_line}: `{snippet}`). \
                 Match tabs, spaces, and indentation exactly."
            );
        }
        None => {}
    }

    format!(
        "{prefix}old_string was not found in {path}. \
         Use read_file to inspect the current content and match indentation and whitespace exactly."
    )
}

enum NearMiss {
    /// Only possible with a `\r` in `old_string`
    LineEnds {
        start: usize,
        end: usize,
    },
    TrailingNewline {
        start: usize,
        end: usize,
    },
    Whitespace {
        start: usize,
        end: usize,
        diff_line: usize,
        snippet: String,
    },
}

/// Detect `^\s*\d+\t` prefixes copied verbatim from `read_file` output, and return both a sample
/// prefix and the text with those prefixes stripped from each line.
fn detect_line_number_prefixes(old: &str) -> Option<(String, String)> {
    let first = old.lines().find(|line| !line.trim().is_empty())?;
    let (sample, _) = split_line_number_prefix(first)?;
    let mut stripped = String::with_capacity(old.len());
    for piece in old.split_inclusive('\n') {
        let rest = split_line_number_prefix(piece)
            .map(|(_, rest)| rest)
            .unwrap_or(piece);
        stripped.push_str(rest);
    }
    Some((sample.to_string(), stripped))
}

fn split_line_number_prefix(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    let digits_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > digits_start && i < bytes.len() && bytes[i] == b'\t' {
        Some((&line[..=i], &line[i + 1..]))
    } else {
        None
    }
}

/// Slide a trimmed-line window over `original` to spot indentation, trailing-newline, or line-end
/// mismatches. `str::lines()` strips `\r\n` (and ignores a trailing newline difference at EOF), so
/// when every line in a matching window is identical modulo a trailing `\r`, report the line-ending
/// cause instead of a misleading indentation hint.
fn find_trimmed_line_match(original: &str, old: &str) -> Option<NearMiss> {
    let old_lines: Vec<&str> = old.lines().collect();
    if old_lines.is_empty() || old_lines.iter().all(|line| line.trim().is_empty()) {
        return None;
    }
    let orig_lines: Vec<&str> = original.lines().collect();
    if old_lines.len() > orig_lines.len() {
        return None;
    }

    for start_idx in 0..=orig_lines.len() - old_lines.len() {
        let window = &orig_lines[start_idx..start_idx + old_lines.len()];
        if window
            .iter()
            .zip(&old_lines)
            .all(|(orig, want)| orig.trim() == want.trim())
        {
            let start = start_idx + 1;
            let end = start_idx + old_lines.len();
            let diff_offset = window.iter().zip(&old_lines).position(|(orig, want)| {
                orig.strip_suffix('\r').unwrap_or(orig) != want.strip_suffix('\r').unwrap_or(want)
            });
            let Some(diff_offset) = diff_offset else {
                if old.contains('\r') {
                    return Some(NearMiss::LineEnds { start, end });
                }
                if old.ends_with('\n') && !original.ends_with('\n') {
                    return Some(NearMiss::TrailingNewline { start, end });
                }
                return None;
            };
            let actual = window[diff_offset];
            let wanted = old_lines[diff_offset];
            let formatted = if actual.contains('\t') || wanted.contains('\t') {
                actual.replace('\t', r"\t")
            } else {
                actual.to_string()
            };
            let snippet = truncate_chars(&formatted, MAX_HINT_SNIPPET_CHARS);
            return Some(NearMiss::Whitespace {
                start,
                end,
                diff_line: start + diff_offset,
                snippet,
            });
        }
    }
    None
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let kept: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{kept}…")
    } else {
        kept
    }
}

fn count_newlines(text: &str) -> usize {
    text.bytes().filter(|&b| b == b'\n').count()
}

/// 1-based line number containing byte offset `pos` (must be on a UTF-8 boundary).
fn line_of(text: &str, pos: usize) -> usize {
    count_newlines(&text[..pos]) + 1
}

/// 1-based line number of the last byte before `end`, excluding a trailing `\n` at `end`.
fn end_line_of(text: &str, end: usize) -> usize {
    let prefix = &text[..end];
    let trimmed = prefix.strip_suffix('\n').unwrap_or(prefix);
    count_newlines(trimmed) + 1
}

fn format_line_span(start: usize, end: usize) -> String {
    if start == end {
        format!("line {start}")
    } else {
        format!("lines {start}-{end}")
    }
}

fn format_line_list(lines: &[usize]) -> String {
    let mut out = lines
        .iter()
        .take(MAX_REPORTED_RANGES)
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if lines.len() > MAX_REPORTED_RANGES {
        out.push_str(", ...");
    }
    out
}

fn push_merged_range(ranges: &mut Vec<(usize, usize)>, range: (usize, usize)) {
    if let Some(last) = ranges.last_mut()
        && range.0 <= last.1
    {
        last.1 = last.1.max(range.1);
        return;
    }
    ranges.push(range);
}

fn format_success(path: &str, outcome: &EditOutcome) -> String {
    let ranges = &outcome.changed_lines;
    let formatted_ranges = ranges
        .iter()
        .take(MAX_REPORTED_RANGES)
        .map(|&(start, end)| {
            if start == end {
                start.to_string()
            } else {
                format!("{start}-{end}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let suffix = if ranges.len() > MAX_REPORTED_RANGES {
        format!(", ... +{} more", ranges.len() - MAX_REPORTED_RANGES)
    } else {
        String::new()
    };
    let single_line = ranges.len() == 1 && ranges[0].0 == ranges[0].1;
    let line_word = if single_line { "line" } else { "lines" };
    if outcome.replacement_count == 1 {
        format!("Edited {path} (1 replacement, {line_word} {formatted_ranges}{suffix})")
    } else {
        format!(
            "Edited {path} ({} replacements: {line_word} {formatted_ranges}{suffix})",
            outcome.replacement_count
        )
    }
}

/// Short UI status parsed from `run()`'s success message; splits from the right so parentheses in
/// a file path cannot confuse it.
pub fn summarize(result: &str) -> String {
    let count = result
        .rsplit_once('(')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|num| num.parse::<usize>().ok());
    match count {
        Some(n) if n > 1 => format!("edited ({n} replacements)"),
        _ => "edited".to_string(),
    }
}

/// Compact preview shown in the 12-line approval panel before the edit runs.
pub fn preview(arguments: &Value) -> String {
    let Ok(args) = parse_edit_args(arguments) else {
        return String::new();
    };
    format_edits(&args.edits, true)
}

/// Full hunk view shown when the user expands a completed edit in the scrollable message list.
pub fn detail(arguments: &Value) -> String {
    let Ok(args) = parse_edit_args(arguments) else {
        return String::new();
    };
    format_edits(&args.edits, false)
}

fn format_edits(edits: &[Edit], compact: bool) -> String {
    let total = edits.len();
    let mut lines = Vec::new();

    if total == 1 {
        let max_side = if compact { 4 } else { DETAIL_MAX_LINES };
        push_edit_hunk(&mut lines, &edits[0], true, max_side, false);
        if edits[0].replace_all {
            lines.push("(replace all)".to_string());
        }
        return lines.join("\n");
    }

    let limit = if compact {
        total.min(MAX_PREVIEW_EDITS)
    } else {
        total
    };
    let (show_context, max_side, inline_overflow) = if !compact {
        (true, DETAIL_MAX_LINES, false)
    } else if total == 2 {
        // 2 edits * (header + up to 2 `-` + up to 2 `+`) = at most 10 lines <= 12.
        (false, 2, false)
    } else {
        // 3 edits * (header + 1 `-` + 1 `+`) + 1 overflow line = at most 10 lines <= 12.
        (false, 1, true)
    };

    for (i, edit) in edits.iter().take(limit).enumerate() {
        let header = if edit.replace_all {
            format!("── edit {}/{total} (replace all) ──", i + 1)
        } else {
            format!("── edit {}/{total} ──", i + 1)
        };
        lines.push(header);
        push_edit_hunk(&mut lines, edit, show_context, max_side, inline_overflow);
    }

    if total > limit {
        lines.push(format!("… and {} more edit(s)", total - limit));
    }

    lines.join("\n")
}

/// Trim identical leading/trailing context lines so the user sees the actual change instead of
/// boilerplate uniqueness context.
fn push_edit_hunk(
    out: &mut Vec<String>,
    edit: &Edit,
    show_context: bool,
    max_side: usize,
    inline_overflow: bool,
) {
    let old_lines: Vec<&str> = edit.old_string.lines().collect();
    let new_lines: Vec<&str> = edit.new_string.lines().collect();
    let (before, old_mid, new_mid, after) = trim_common_lines(&old_lines, &new_lines);
    let (old_shown, new_shown) = if old_mid.is_empty() && new_mid.is_empty() {
        (old_lines.as_slice(), new_lines.as_slice())
    } else {
        (old_mid, new_mid)
    };

    if show_context && let Some(ctx) = before {
        out.push(format!("  {ctx}"));
    }
    push_side(out, '-', old_shown, max_side, inline_overflow);
    push_side(out, '+', new_shown, max_side, inline_overflow);
    if show_context && let Some(ctx) = after {
        out.push(format!("  {ctx}"));
    }
}

fn push_side(
    out: &mut Vec<String>,
    sign: char,
    lines: &[&str],
    max_rows: usize,
    inline_overflow: bool,
) {
    if lines.len() <= max_rows {
        for line in lines {
            out.push(format!("{sign} {line}"));
        }
        return;
    }
    if inline_overflow || max_rows <= 1 {
        let rest = lines.len() - 1;
        out.push(format!("{sign} {} … (+{rest} more)", lines[0]));
        return;
    }
    // Keep total emitted rows strictly <= max_rows by spending the last slot on "…".
    for line in &lines[..max_rows - 1] {
        out.push(format!("{sign} {line}"));
    }
    out.push("…".to_string());
}

fn trim_common_lines<'a>(
    old_lines: &'a [&'a str],
    new_lines: &'a [&'a str],
) -> (
    Option<&'a str>,
    &'a [&'a str],
    &'a [&'a str],
    Option<&'a str>,
) {
    let prefix = old_lines
        .iter()
        .zip(new_lines)
        .take_while(|(a, b)| a == b)
        .count();
    let old_rest = &old_lines[prefix..];
    let new_rest = &new_lines[prefix..];
    let suffix = old_rest
        .iter()
        .rev()
        .zip(new_rest.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let before = (prefix > 0).then(|| old_lines[prefix - 1]);
    let after = (suffix > 0).then(|| old_rest[old_rest.len() - suffix]);
    let old_mid = &old_rest[..old_rest.len() - suffix];
    let new_mid = &new_rest[..new_rest.len() - suffix];
    (before, old_mid, new_mid, after)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn run(args: &Value) -> anyhow::Result<String> {
        super::run(args, &Plan::none()).await
    }

    async fn check(args: &Value) -> anyhow::Result<()> {
        super::check(args, &Plan::none()).await
    }

    fn edit(old: &str, new: &str) -> Edit {
        Edit {
            old_string: old.to_string(),
            new_string: new.to_string(),
            replace_all: false,
        }
    }

    fn edit_all(old: &str, new: &str) -> Edit {
        Edit {
            old_string: old.to_string(),
            new_string: new.to_string(),
            replace_all: true,
        }
    }

    fn temp_path(name: &str) -> std::path::PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("capy-edit-{name}-{}-{id}", std::process::id()))
    }

    #[test]
    fn single_and_multi_disjoint_edits() {
        // Case 1: single edit
        let out = apply_edits("a\nb\nc\n", &[edit("b", "B")], "f.txt").unwrap();
        assert_eq!(out.new_content, "a\nB\nc\n");
        assert_eq!(out.replacement_count, 1);
        assert_eq!(out.changed_lines, vec![(2, 2)]);
        assert_eq!(
            format_success("f.txt", &out),
            "Edited f.txt (1 replacement, line 2)"
        );

        // Case 2: multiple disjoint edits in reverse order
        let out = apply_edits(
            "one\ntwo\nthree\nfour\n",
            &[edit("four", "4"), edit("one", "1")],
            "f.txt",
        )
        .unwrap();
        assert_eq!(out.new_content, "1\ntwo\nthree\n4\n");
        assert_eq!(out.replacement_count, 2);
        assert_eq!(out.changed_lines, vec![(1, 1), (4, 4)]);
        assert_eq!(
            format_success("f.txt", &out),
            "Edited f.txt (2 replacements: lines 1, 4)"
        );
    }

    #[test]
    fn matched_against_original_not_sequential() {
        // Case 3: edit 1 matches original "beta", not the "beta" inserted by edit 0
        let out = apply_edits(
            "alpha\nbeta\n",
            &[edit("alpha", "beta"), edit("beta", "gamma")],
            "f.txt",
        )
        .unwrap();
        assert_eq!(out.new_content, "beta\ngamma\n");
    }

    #[test]
    fn line_shift_same_line_adjacent_replace_all_deletion_trailing_and_utf8() {
        // Case 4: earlier edit adds lines, shifting later edit's reported line number
        let out = apply_edits(
            "a\nb\nc\n",
            &[edit("a", "a1\na2\na3"), edit("c", "C")],
            "f.txt",
        )
        .unwrap();
        assert_eq!(out.new_content, "a1\na2\na3\nb\nC\n");
        assert_eq!(out.changed_lines, vec![(1, 3), (5, 5)]);
        assert_eq!(
            format_success("f.txt", &out),
            "Edited f.txt (2 replacements: lines 1-3, 5)"
        );

        // Case 5: same-line disjoint edits collapse to a single line in summary
        let out = apply_edits(
            "let foo = bar + baz;\n",
            &[edit("foo", "x"), edit("baz", "y")],
            "f.rs",
        )
        .unwrap();
        assert_eq!(out.new_content, "let x = bar + y;\n");
        assert_eq!(out.changed_lines, vec![(1, 1)]);
        assert_eq!(
            format_success("f.rs", &out),
            "Edited f.rs (2 replacements: line 1)"
        );

        // Case 6: adjacent (touching) spans are allowed
        let out = apply_edits("foobar\n", &[edit("foo", "X"), edit("bar", "Y")], "f.txt").unwrap();
        assert_eq!(out.new_content, "XY\n");

        // Case 7: per-edit replace_all combined with a targeted unique edit
        let out = apply_edits(
            "use a::foo;\nfn x() { foo(); foo(); }\n",
            &[
                edit("use a::foo;", "use b::bar;"),
                edit_all("foo()", "bar()"),
            ],
            "f.rs",
        )
        .unwrap();
        assert_eq!(out.new_content, "use b::bar;\nfn x() { bar(); bar(); }\n");
        assert_eq!(out.replacement_count, 3);
        assert_eq!(out.changed_lines, vec![(1, 1), (2, 2)]);

        // Case 8: deletion (new_string == "")
        let out = apply_edits(
            "keep\ndelete me\nkeep2\n",
            &[edit("delete me\n", "")],
            "f.txt",
        )
        .unwrap();
        assert_eq!(out.new_content, "keep\nkeep2\n");
        assert_eq!(out.changed_lines, vec![(2, 2)]);

        // Case 9: trailing newline absence is preserved
        let out = apply_edits("a\nb", &[edit("b", "B")], "f.txt").unwrap();
        assert_eq!(out.new_content, "a\nB");

        // Case 13: multi-byte UTF-8 (CJK + emoji)
        let out = apply_edits("你好\n🦀世界\n", &[edit("🦀", "🐦")], "f.txt").unwrap();
        assert_eq!(out.new_content, "你好\n🐦世界\n");
        assert_eq!(out.changed_lines, vec![(2, 2)]);
    }

    #[test]
    fn caps_reported_line_ranges_at_ten() {
        let content = (1..=12).map(|n| format!("hit {n}\n")).collect::<String>();
        let out = apply_edits(&content, &[edit_all("hit", "ok")], "f.txt").unwrap();
        assert_eq!(
            format_success("f.txt", &out),
            "Edited f.txt (12 replacements: lines 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, ... +2 more)"
        );
    }

    #[test]
    fn validation_and_overlap_errors() {
        // Case 14: empty edits array
        let err = apply_edits("a\n", &[], "f.txt").unwrap_err().to_string();
        assert_eq!(err, "edits must contain at least one edit.");

        // Case 15: empty old_string
        let err = apply_edits("a\n", &[edit("", "x")], "f.txt")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "old_string must not be empty.");

        // Case 16: identical old_string and new_string
        let err = apply_edits("a\n", &[edit("a", "a")], "f.txt")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "old_string and new_string are identical (no change).");

        // Empty file hint
        let err = apply_edits("", &[edit("a", "b")], "f.txt")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "old_string was not found in f.txt (file is empty; use write_file to populate it)."
        );

        // Case 21: multiple matches lists count and line numbers (capped at 10)
        let err = apply_edits("x\ny\nx\nz\nx\n", &[edit("x", "X")], "f.txt")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "old_string matches 3 times in f.txt (lines 1, 3, 5). \
             Include more surrounding lines to make it unique, or set replace_all: true to replace all occurrences."
        );
        let many = "x\n".repeat(12);
        let err = apply_edits(&many, &[edit("x", "X")], "f.txt")
            .unwrap_err()
            .to_string();
        assert!(err.contains("(lines 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, ...)"));

        // Duplicate line numbers are deduped while preserving match count and singular "line"
        let err = apply_edits("foo\nbar\nx + x\n", &[edit("x", "X")], "f.txt")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "old_string matches 2 times in f.txt (line 3). \
             Include more surrounding lines to make it unique, or set replace_all: true to replace all occurrences."
        );
        let err = apply_edits("x x\ny\nx\n", &[edit("x", "X")], "f.txt")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "old_string matches 3 times in f.txt (lines 1, 3). \
             Include more surrounding lines to make it unique, or set replace_all: true to replace all occurrences."
        );

        // Case 22: partial overlap
        let err = apply_edits("abcdef\n", &[edit("abcd", "1"), edit("cdef", "2")], "f.txt")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "edits[0] and edits[1] overlap in f.txt (around line 1). \
             Merge them into one edit or target disjoint regions."
        );

        // Case 23: nested and identical overlaps
        let err = apply_edits("abcdef\n", &[edit("abcdef", "1"), edit("cd", "2")], "f.txt")
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("edits[0] and edits[1] overlap in f.txt (around line 1)."));
        let err = apply_edits("abcdef\n", &[edit("cd", "1"), edit("cd", "2")], "f.txt")
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("edits[0] and edits[1] overlap in f.txt (around line 1)."));

        // Case 24: replace_all overlapping a unique edit
        let err = apply_edits(
            "foo bar\nfoo baz\n",
            &[edit_all("foo", "X"), edit("foo baz", "Y")],
            "f.txt",
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "edits[0] and edits[1] overlap in f.txt (around line 2). \
             Merge them into one edit or target disjoint regions."
        );

        // Case 25: multi-error aggregation collects all failing edits at once
        let err = apply_edits(
            "a\nb\nb\n",
            &[edit("a", "A"), edit("missing", "X"), edit("b", "B")],
            "f.txt",
        )
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("2 edits failed in f.txt (no changes written):\n"));
        assert!(err.contains("- edits[1]: old_string was not found in f.txt."));
        assert!(err.contains("- edits[2]: old_string matches 2 times in f.txt (lines 2, 3)."));
    }

    #[test]
    fn not_found_near_miss_hints() {
        // Case 18: stray read_file line-number prefixes
        let err = apply_edits(
            "fn main() {\n    hi();\n}\n",
            &[edit("1\tfn main() {\n2\t    hi();", "fn main() {}")],
            "main.rs",
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "old_string was not found in main.rs. Hint: old_string appears to include \
             read_file line-number prefixes (e.g. \"1\\t\"); removing them matches at line 1. \
             Omit line numbers from old_string."
        );

        // Case 19: indentation / tab mismatch via trimmed-line window
        let err = apply_edits(
            "fn f() {\n\tlet x = 1;\n}\n",
            &[edit("    let x = 1;", "    let x = 2;")],
            "f.rs",
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "old_string was not found in f.rs. Hint: found a match ignoring \
             indentation/whitespace at line 2 (actual line 2: `\\tlet x = 1;`). \
             Match tabs, spaces, and indentation exactly."
        );

        // A `\r` is meant as it is written, and this file has none
        let err = apply_edits("a\nb\n", &[edit("a\r\nb", "a\r\nB")], "unix.txt")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "old_string was not found in unix.txt. Hint: it matches at lines 1-2 except for the \
             line ends. Write \\n in old_string and new_string: edit_file keeps the file's own line ends."
        );

        // Trailing newline mismatch at EOF: report that directly instead of an indentation hint
        let err = apply_edits("a\nb", &[edit("a\nb\n", "a\nB\n")], "eof.txt")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "old_string was not found in eof.txt. Hint: old_string matches at lines 1-2 \
             and differs from eof.txt only in a trailing newline at the end of the file. \
             Remove the trailing newline from old_string."
        );
    }

    #[test]
    fn a_file_keeps_its_own_line_ends() {
        let edited = |file: &str, edits: &[Edit]| apply_edits(file, edits, "f").unwrap();
        for (file, old, new, after) in [
            // Several lines, more than before, fewer, and none
            ("a\r\nb\r\nc\r\n", "a\nb", "A\nx\nB", "A\r\nx\r\nB\r\nc\r\n"),
            ("a\r\nb\r\nc\r\n", "a\nb\n", "ab\n", "ab\r\nc\r\n"),
            ("a\r\nb\r\nc\r\n", "\nb", "", "a\r\nc\r\n"),
            // One line becomes two, also the last one, which has no end
            ("a\r\nb\r\n", "a", "a\nx", "a\r\nx\r\nb\r\n"),
            ("a\r\nb", "b", "b\nx\n", "a\r\nb\r\nx\r\n"),
            // Two lines become one, without a `\r` that stays
            ("a\r\nb\r\n", "\n", " ", "a b "),
            // Both ways in one file: as it is where the edit is
            ("a\r\nb\nc\nd\r\n", "b\nc", "b\nx\nc", "a\r\nb\nx\nc\nd\r\n"),
            ("a\nb\r\nc\r\nd\n", "b\nc", "B\nC", "a\nB\r\nC\r\nd\n"),
            ("a\r\nb\nc\r\n", "a\nb\nc", "A\nB\nC", "A\r\nB\nC\r\n"),
            ("a\nb\r\n", "b", "b\nc", "a\nb\r\nc\r\n"),
            // Everything else stays byte for byte: a BOM, a `\r` that ends no line
            (
                "\u{feff}a\r\nb\rc\r\r\n",
                "a\nb",
                "A\nB",
                "\u{feff}A\r\nB\rc\r\r\n",
            ),
            // Text of several bytes
            ("é\r\n漢\r\n😀", "漢\n😀", "漢\n字", "é\r\n漢\r\n字"),
            // Who writes a `\r` gets what is written
            ("a\r\nb\r\n", "a\r\n", "a\n", "a\nb\r\n"),
            ("a\nb\n", "a\n", "a\r\n", "a\r\nb\n"),
        ] {
            let all = [edit_all(old, new)];
            assert_eq!(edited(file, &all).new_content, after, "{old:?} in {file:?}");
        }
        // Several edits, and the lines that changed
        let edits = [edit("d\ne", "D"), edit("a\nb", "a\nx\nb")];
        let out = edited("a\r\nb\r\nc\r\nd\r\ne\r\n", &edits);
        assert_eq!(out.new_content, "a\r\nx\r\nb\r\nc\r\nD\r\n");
        assert_eq!(out.changed_lines, [(1, 3), (5, 5)]);
        // The same text with different line ends is there twice
        let error = apply_edits("a\r\nb\r\na\nb\n", &[edit("a\nb", "x")], "f").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("matches 2 times in f (lines 1, 3)")
        );
        // The end of the file is still no line's end
        let error = apply_edits("a\r\nb", &[edit("a\nb\n", "x\n")], "f").unwrap_err();
        assert!(
            error.to_string().contains("only in a trailing newline"),
            "{error}"
        );
    }

    #[test]
    fn legacy_single_edit_parsing_and_mixed_rejection() {
        // Case 26: legacy flat form accepted when edits is absent
        let args = parse_edit_args(&json!({
            "path": "a.rs",
            "old_string": "x",
            "new_string": "y",
            "replace_all": true,
        }))
        .unwrap();
        assert_eq!(args.path, "a.rs");
        assert_eq!(args.edits.len(), 1);
        assert!(args.edits[0].replace_all);

        // Mixed form rejected loudly
        let err = parse_edit_args(&json!({
            "path": "a.rs",
            "edits": [{"old_string": "a", "new_string": "b"}],
            "old_string": "x",
            "new_string": "y",
        }))
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "pass either edits or top-level old_string/new_string, not both."
        );

        // Empty edits array rejected in parser too
        let err = parse_edit_args(&json!({"path": "a.rs", "edits": []}))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "edits must contain at least one edit.");
    }

    #[test]
    fn preview_budget_and_detail_view() {
        // Case 28: 4 edits with unchanged context lines stay within the 12-line approval budget
        let args = json!({
            "path": "src/lib.rs",
            "edits": [
                {
                    "old_string": "ctx1\nold1a\nold1b\nctx2",
                    "new_string": "ctx1\nnew1a\nnew1b\nctx2"
                },
                {
                    "old_string": "old2",
                    "new_string": "new2",
                    "replace_all": true
                },
                {
                    "old_string": "ctx3\nold3\nctx4",
                    "new_string": "ctx3\nnew3\nctx4"
                },
                {
                    "old_string": "old4",
                    "new_string": "new4"
                }
            ]
        });
        let p = preview(&args);
        assert!(p.lines().count() <= 12, "preview exceeded 12 lines:\n{p}");
        assert!(p.contains("── edit 1/4 ──"));
        assert!(p.contains("── edit 2/4 (replace all) ──"));
        assert!(p.contains("── edit 3/4 ──"));
        assert!(p.contains("… and 1 more edit(s)"));
        assert!(!p.contains("ctx1"));

        // detail() keeps all edits and 1 line of context without the 12-line approval cap
        let d = detail(&args);
        assert!(d.contains("── edit 4/4 ──"));
        assert!(d.contains("  ctx1"));
        assert!(d.contains("- old1a"));
        assert!(d.contains("- old1b"));
        assert!(d.contains("+ new4"));

        // summarize() handles paths containing parentheses
        assert_eq!(
            summarize("Edited a (1).rs (1 replacement, line 2)"),
            "edited"
        );
        assert_eq!(
            summarize("Edited a (1).rs (3 replacements: lines 1, 2, 5)"),
            "edited (3 replacements)"
        );
    }

    #[tokio::test]
    async fn io_errors_all_or_nothing_and_dry_run() {
        // Missing file
        let missing = temp_path("missing");
        let missing_str = missing.to_str().unwrap();
        let err = run(&json!({
            "path": missing_str,
            "edits": [{"old_string": "a", "new_string": "b"}]
        }))
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            format!(
                "file not found: {missing_str}. Check the path, or use write_file to create a new file."
            )
        );

        // Non-UTF-8 file
        let binary = temp_path("binary");
        std::fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
        let binary_str = binary.to_str().unwrap();
        let err = run(&json!({
            "path": binary_str,
            "edits": [{"old_string": "a", "new_string": "b"}]
        }))
        .await
        .unwrap_err()
        .to_string();
        std::fs::remove_file(&binary).unwrap();
        assert_eq!(
            err,
            format!(
                "cannot edit {binary_str}: file is not valid UTF-8 (may be binary or another encoding)."
            )
        );

        // All-or-nothing on disk + dry-run check does not write even when valid
        let file = temp_path("atomic");
        std::fs::write(&file, "a\nb\n").unwrap();
        let file_str = file.to_str().unwrap();

        let bad_args = json!({
            "path": file_str,
            "edits": [
                {"old_string": "a", "new_string": "A"},
                {"old_string": "nope", "new_string": "X"}
            ]
        });
        assert!(check(&bad_args).await.is_err());
        assert!(run(&bad_args).await.is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\nb\n");

        let good_args = json!({
            "path": file_str,
            "edits": [{"old_string": "a", "new_string": "A"}]
        });
        assert!(check(&good_args).await.is_ok());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\nb\n");
        let ok = run(&good_args).await.unwrap();
        assert_eq!(ok, format!("Edited {file_str} (1 replacement, line 1)"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "A\nb\n");

        std::fs::remove_file(&file).unwrap();
    }
}
