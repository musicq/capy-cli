//! Agent Skills discovery, frontmatter parsing, prompt disclosure, and slash invocation.
//!
//! Follows the Agent Skills specification (agentskills.io): each skill is a directory
//! containing a `SKILL.md` with YAML frontmatter (`name` and `description`) followed by
//! Markdown instructions and optional sibling files (`scripts/`, `references/`, `assets/`).
//!
//! Discovery runs once at session start and stays frozen for the session so the system
//! prompt's KV cache prefix remains stable. Only frontmatter metadata goes into the system
//! prompt (progressive disclosure); full instructions are read on demand either by the model
//! via `read_file` or when the user invokes `/<skill-name> [args]`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use unicode_width::UnicodeWidthChar;

/// Maximum `SKILL.md` file size read during discovery or slash invocation.
const MAX_SKILL_FILE_BYTES: u64 = 128 * 1024;
/// Maximum byte size of the YAML frontmatter block inside `SKILL.md`.
const MAX_FRONTMATTER_BYTES: usize = 16 * 1024;
/// Maximum number of skills loaded per session across all roots.
const MAX_SKILLS: usize = 100;
/// Maximum `name` length in characters per the Agent Skills spec.
const MAX_NAME_CHARS: usize = 64;
/// Maximum `description` length in characters per the Agent Skills spec.
const MAX_DESCRIPTION_CHARS: usize = 1024;

/// Where a skill was discovered, ordered by precedence (first wins on duplicate names).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSource {
    ProjectCapy,
    ProjectAgents,
    ProjectClaude,
    User,
}

impl SkillSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::ProjectCapy => "project (.capy/skills)",
            Self::ProjectAgents => "project (.agents/skills)",
            Self::ProjectClaude => "project (.claude/skills)",
            Self::User => "user (~/.capy/skills)",
        }
    }
}

/// Metadata for one validated skill. Bodies are not held in memory or injected into the prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub source: SkillSource,
    /// Absolute path to the skill's `SKILL.md`.
    pub path: PathBuf,
    /// Absolute path to the skill's directory (parent of `path`).
    pub dir: PathBuf,
}

/// Frozen session-start set of discovered skills and any single startup warning.
#[derive(Debug, Clone, Default)]
pub struct SkillCatalog {
    /// Sorted by `name` for deterministic prompt rendering and UI listings.
    skills: Vec<Skill>,
    /// Single startup warning summarizing invalid skills, shadowed duplicates, and cap overflow.
    warning: Option<String>,
}

impl SkillCatalog {
    /// Discover skills from project roots (in precedence order) and then `~/.capy/skills`.
    /// Project roots: `<workspace_root>/.capy/skills`, `.agents/skills`, `.claude/skills`.
    pub fn discover(workspace_root: &Path, home: Option<&Path>) -> Self {
        let workspace_abs = absolutize(workspace_root);
        let mut roots = vec![
            (
                SkillSource::ProjectCapy,
                workspace_abs.join(".capy").join("skills"),
            ),
            (
                SkillSource::ProjectAgents,
                workspace_abs.join(".agents").join("skills"),
            ),
            (
                SkillSource::ProjectClaude,
                workspace_abs.join(".claude").join("skills"),
            ),
        ];
        if let Some(home) = home {
            roots.push((
                SkillSource::User,
                absolutize(home).join(".capy").join("skills"),
            ));
        }
        Self::discover_from_roots(&roots, MAX_SKILLS, MAX_SKILL_FILE_BYTES)
    }

    /// Construct a catalog from pre-built skills (sorted by name) and an optional warning.
    #[cfg(test)]
    pub fn from_skills(mut skills: Vec<Skill>, warning: Option<String>) -> Self {
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        Self { skills, warning }
    }

    fn discover_from_roots(
        roots: &[(SkillSource, PathBuf)],
        max_skills: usize,
        max_file_bytes: u64,
    ) -> Self {
        let mut loaded: Vec<Skill> = Vec::new();
        let mut seen_names: HashMap<String, SkillSource> = HashMap::new();
        let mut seen_roots: HashSet<PathBuf> = HashSet::new();
        let mut issues: Vec<String> = Vec::new();
        let mut cap_skipped: usize = 0;

        for (source, root) in roots {
            let dedup_key = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
            if !seen_roots.insert(dedup_key) {
                continue;
            }
            let Ok(read_dir) = fs::read_dir(root) else {
                continue;
            };
            let mut entries: Vec<_> = read_dir.filter_map(Result::ok).collect();
            entries.sort_by_key(|entry| entry.file_name());

            for entry in entries {
                let dir_os = entry.file_name();
                let Some(dir_name) = dir_os.to_str() else {
                    continue;
                };
                if dir_name.starts_with('.') {
                    continue;
                }
                let skill_dir = entry.path();
                if !fs::metadata(&skill_dir).is_ok_and(|meta| meta.is_dir()) {
                    continue;
                }
                let skill_md = skill_dir.join("SKILL.md");
                let Ok(meta) = fs::metadata(&skill_md) else {
                    // Only folders containing SKILL.md are treated as skill folders.
                    if skill_md.symlink_metadata().is_ok() {
                        issues.push(format!("`{}`: unreadable `SKILL.md`", skill_md.display()));
                    }
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                if meta.len() > max_file_bytes {
                    issues.push(format!(
                        "`{}`: exceeds {} KiB limit",
                        skill_md.display(),
                        max_file_bytes / 1024
                    ));
                    continue;
                }
                let content = match fs::read_to_string(&skill_md) {
                    Ok(content) => content,
                    Err(err) => {
                        issues.push(format!(
                            "`{}`: cannot read file ({err})",
                            skill_md.display()
                        ));
                        continue;
                    }
                };
                if content.len() as u64 > max_file_bytes {
                    issues.push(format!(
                        "`{}`: exceeds {} KiB limit",
                        skill_md.display(),
                        max_file_bytes / 1024
                    ));
                    continue;
                }
                let (name, description) = match parse_skill_frontmatter(&content, dir_name) {
                    Ok(parsed) => parsed,
                    Err(reason) => {
                        issues.push(format!("`{}`: {reason}", skill_md.display()));
                        continue;
                    }
                };
                if let Some(first_source) = seen_names.get(&name) {
                    issues.push(format!(
                        "`{}`: duplicate skill `{name}` (already loaded from {})",
                        skill_md.display(),
                        first_source.label()
                    ));
                    continue;
                }
                if loaded.len() >= max_skills {
                    cap_skipped += 1;
                    continue;
                }
                seen_names.insert(name.clone(), *source);
                loaded.push(Skill {
                    name,
                    description,
                    source: *source,
                    path: skill_md,
                    dir: skill_dir,
                });
            }
        }

        if cap_skipped > 0 {
            issues.push(format!(
                "skipped {cap_skipped} extra skill(s) over the {max_skills}-skill limit"
            ));
        }

        loaded.sort_by(|a, b| a.name.cmp(&b.name));
        let warning = (!issues.is_empty()).then(|| {
            let mut msg = format!("⚠ Skipped {} skill issue(s) at startup:", issues.len());
            for issue in &issues {
                msg.push_str("\n- ");
                msg.push_str(issue);
            }
            msg
        });

        Self {
            skills: loaded,
            warning,
        }
    }

    /// Loaded skills, sorted deterministically by name.
    pub fn skills(&self) -> &[Skill] {
        &self.skills
    }

    /// Look up a loaded skill by exact name.
    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills
            .binary_search_by(|skill| skill.name.as_str().cmp(name))
            .ok()
            .map(|idx| &self.skills[idx])
    }

    /// Single startup warning for invalid/duplicate/capped skills, if any.
    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    /// Render the progressive-disclosure `# Skills` prompt section.
    /// Returns `None` when no skills are loaded. Only frontmatter metadata and absolute paths
    /// are included—never skill bodies—and entries are sorted deterministically by name.
    pub fn render_prompt_section(&self) -> Option<String> {
        if self.skills.is_empty() {
            return None;
        }
        let mut out = String::from(
            "# Skills\n\
             The following skills provide specialized instructions for specific tasks. \
             When a task matches a skill's description, read its `SKILL.md` file with `read_file` \
             before acting. Relative paths referenced inside a skill resolve from that skill's \
             folder (the directory containing its `SKILL.md`).\n\n\
             <available_skills>\n",
        );
        for skill in &self.skills {
            out.push_str("<skill>\n<name>");
            out.push_str(&xml_escape(&skill.name));
            out.push_str("</name>\n<description>");
            out.push_str(&xml_escape(&collapse_whitespace(&skill.description)));
            out.push_str("</description>\n<location>");
            out.push_str(&xml_escape(&skill.path.display().to_string()));
            out.push_str("</location>\n</skill>\n");
        }
        out.push_str("</available_skills>");
        Some(out)
    }

    /// Human-readable Markdown summary for `/skills`.
    pub fn describe(&self, is_builtin: impl Fn(&str) -> bool) -> String {
        if self.skills.is_empty() {
            return "No skills loaded.\n\n\
                    Capy looks for `*/SKILL.md` in `.capy/skills`, `.agents/skills`, \
                    `.claude/skills` (project) and `~/.capy/skills` (user) at session start."
                .to_string();
        }
        let mut out = format!("Loaded skills ({}):\n", self.skills.len());
        for skill in &self.skills {
            let slash = format!("/{}", skill.name);
            let desc = collapse_whitespace(&skill.description);
            out.push_str(&format!("\n- `{slash}` — {desc}  \n"));
            out.push_str(&format!(
                "  {} · `{}`",
                skill.source.label(),
                skill.path.display()
            ));
            if is_builtin(&slash) {
                out.push_str(&format!(
                    " (slash invocation shadowed by built-in `{slash}`)"
                ));
            }
        }
        out
    }
}

/// Check if user input invokes a loaded skill (`/<skill-name> [args]`).
/// Built-in command names always win over skill names.
pub fn parse_invocation<'a>(
    text: &'a str,
    catalog: &'a SkillCatalog,
    is_builtin: impl Fn(&str) -> bool,
) -> Option<(&'a Skill, Option<&'a str>)> {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let (slash_name, rest) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    if is_builtin(slash_name) {
        return None;
    }
    let name = slash_name.strip_prefix('/')?;
    let skill = catalog.get(name)?;
    let args = Some(rest.trim()).filter(|s| !s.is_empty());
    Some((skill, args))
}

/// Read a skill's `SKILL.md` on demand and build the user message sent to the model.
pub fn load_invocation_message(skill: &Skill, args: Option<&str>) -> anyhow::Result<String> {
    let meta = fs::metadata(&skill.path)
        .with_context(|| format!("cannot access {}", skill.path.display()))?;
    if meta.len() > MAX_SKILL_FILE_BYTES {
        bail!(
            "{} exceeds {} KiB limit",
            skill.path.display(),
            MAX_SKILL_FILE_BYTES / 1024
        );
    }
    let content = fs::read_to_string(&skill.path)
        .with_context(|| format!("cannot read {}", skill.path.display()))?;
    if content.len() as u64 > MAX_SKILL_FILE_BYTES {
        bail!(
            "{} exceeds {} KiB limit",
            skill.path.display(),
            MAX_SKILL_FILE_BYTES / 1024
        );
    }
    let (_, body) = split_frontmatter(&content).map_err(|reason| {
        anyhow::anyhow!("invalid SKILL.md ({}): {reason}", skill.path.display())
    })?;
    Ok(format_invocation_message(skill, body, args))
}

/// Build the expanded user message containing the skill's folder path, `SKILL.md` body, and args.
pub fn format_invocation_message(skill: &Skill, body: &str, args: Option<&str>) -> String {
    let dir = skill.dir.display();
    let body = body.trim();
    let mut out = format!(
        "<skill name=\"{}\" dir=\"{dir}\">\n\
         Base directory for this skill: {dir}\n\
         Resolve any relative paths in the instructions below from this directory.\n",
        skill.name
    );
    if !body.is_empty() {
        out.push('\n');
        out.push_str(body);
        out.push('\n');
    }
    out.push_str("</skill>");
    if let Some(args) = args.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("\n\n");
        out.push_str(args);
    }
    out
}

/// Collapse internal whitespace/newlines and truncate to at most `max_width` terminal columns,
/// appending `…` when truncated.
pub fn truncate_description(description: &str, max_width: usize) -> String {
    let clean = collapse_whitespace(description);
    if max_width == 0 {
        return String::new();
    }
    let total_width: usize = clean.chars().map(|c| c.width().unwrap_or(0)).sum();
    if total_width <= max_width {
        return clean;
    }
    let limit = max_width.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0;
    for ch in clean.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > limit {
            break;
        }
        out.push(ch);
        used += w;
    }
    let trimmed = out.trim_end().to_string();
    format!("{trimmed}…")
}

/// Make `path` absolute without collapsing symlink directory names.
fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Parse and validate `SKILL.md` YAML frontmatter per the Agent Skills spec.
/// Returns `(name, description)` on success or a concise error reason.
fn parse_skill_frontmatter(
    content: &str,
    expected_dir_name: &str,
) -> Result<(String, String), String> {
    let (frontmatter, _body) = split_frontmatter(content)?;
    if frontmatter.len() > MAX_FRONTMATTER_BYTES {
        return Err(format!(
            "frontmatter exceeds {} KiB limit",
            MAX_FRONTMATTER_BYTES / 1024
        ));
    }
    let fields = parse_yaml_top_level(frontmatter)?;

    let name = match fields.get("name") {
        Some(Some(value)) => value.clone(),
        Some(None) => return Err("`name` must be a non-empty string".to_string()),
        None => return Err("missing required `name` field".to_string()),
    };
    validate_name(&name, expected_dir_name)?;

    let description = match fields.get("description") {
        Some(Some(value)) => value.trim().to_string(),
        Some(None) => return Err("`description` must be a non-empty string".to_string()),
        None => return Err("missing required `description` field".to_string()),
    };
    validate_description(&description)?;

    Ok((name, description))
}

/// Validate `name` against the Agent Skills specification:
/// 1–64 chars, Unicode lowercase alphanumeric and `-`, no leading/trailing `-`, no `--`,
/// and must match the parent directory name.
fn validate_name(name: &str, expected_dir_name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("`name` must not be empty".to_string());
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("`name` exceeds {MAX_NAME_CHARS} characters"));
    }
    if name.starts_with('-') || name.ends_with('-') {
        return Err(format!(
            "invalid `name` `{name}`: must not start or end with `-`"
        ));
    }
    if name.contains("--") {
        return Err(format!(
            "invalid `name` `{name}`: must not contain consecutive hyphens `--`"
        ));
    }
    if name != name.to_lowercase() || !name.chars().all(|c| c == '-' || c.is_alphanumeric()) {
        return Err(format!(
            "invalid `name` `{name}`: use only lowercase letters, digits, and hyphens"
        ));
    }
    if name != expected_dir_name {
        return Err(format!(
            "`name` `{name}` does not match folder `{expected_dir_name}`"
        ));
    }
    Ok(())
}

/// Validate `description` against the Agent Skills specification: non-empty, 1–1024 characters.
fn validate_description(description: &str) -> Result<(), String> {
    if description.is_empty() {
        return Err("`description` must not be empty".to_string());
    }
    if description.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(format!(
            "`description` exceeds {MAX_DESCRIPTION_CHARS} characters"
        ));
    }
    Ok(())
}

/// Split a `SKILL.md` file into `(frontmatter, body)`. Supports LF and CRLF and optional UTF-8 BOM.
fn split_frontmatter(content: &str) -> Result<(&str, &str), String> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let (first_line, after_first) = split_next_line(content);
    if strip_cr(first_line).trim_end_matches([' ', '\t']) != "---" {
        return Err("missing YAML frontmatter opening `---`".to_string());
    }
    let Some(rest) = after_first else {
        return Err("unclosed YAML frontmatter".to_string());
    };

    let mut offset = 0usize;
    let mut cursor = rest;
    loop {
        let (line, next) = split_next_line(cursor);
        let marker = strip_cr(line).trim_end_matches([' ', '\t']);
        if marker == "---" || marker == "..." {
            let frontmatter = &rest[..offset];
            let body = next.unwrap_or("");
            return Ok((frontmatter, body));
        }
        match next {
            Some(remaining) => {
                offset = rest.len() - remaining.len();
                cursor = remaining;
            }
            None => return Err("unclosed YAML frontmatter".to_string()),
        }
    }
}

/// Split `s` at the first `\n`, returning `(line_without_lf, Some(rest))` or `(s, None)`.
fn split_next_line(s: &str) -> (&str, Option<&str>) {
    match s.find('\n') {
        Some(pos) => (&s[..pos], Some(&s[pos + 1..])),
        None => (s, None),
    }
}

fn strip_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

/// Parse top-level `key: value` pairs from YAML frontmatter.
/// String scalars are stored as `Some(String)`; nested mappings, sequences, or null values
/// are stored as `None` (so optional nested fields like `metadata:` are skipped without
/// confusing their indented keys for top-level fields).
fn parse_yaml_top_level(frontmatter: &str) -> Result<HashMap<String, Option<String>>, String> {
    let lines: Vec<&str> = frontmatter.split('\n').map(strip_cr).collect();
    let mut fields: HashMap<String, Option<String>> = HashMap::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        if line.starts_with([' ', '\t']) {
            return Err(format!(
                "unexpected indentation in frontmatter: `{trimmed}`"
            ));
        }
        let Some((raw_key, rest)) = split_yaml_key_value(line) else {
            return Err(format!("invalid frontmatter line: `{trimmed}`"));
        };
        let key = unquote_key(raw_key)?;
        let rest = rest.trim_start_matches([' ', '\t']);
        i += 1;

        let value = if rest.starts_with('|') || rest.starts_with('>') {
            let val = parse_block_scalar(rest, &lines, &mut i)?;
            Some(val)
        } else if rest.is_empty() || rest.starts_with('#') {
            parse_empty_or_nested(&lines, &mut i)?
        } else if rest.starts_with('\'') {
            let val = parse_single_quoted(rest, &lines, &mut i)?;
            Some(val)
        } else if rest.starts_with('"') {
            let val = parse_double_quoted(rest, &lines, &mut i)?;
            Some(val)
        } else if rest.starts_with('[') || rest.starts_with('{') {
            // Flow sequence/mapping (e.g. tags: [a, b]): skip multiline continuation if needed.
            skip_indented_block(&lines, &mut i);
            None
        } else {
            let val = parse_plain_scalar(rest, &lines, &mut i);
            if is_yaml_null(&val) { None } else { Some(val) }
        };

        fields.insert(key, value);
    }

    Ok(fields)
}

/// Split a top-level YAML line on the first `:` that ends the line or is followed by whitespace.
fn split_yaml_key_value(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b':' {
            let next = bytes.get(idx + 1).copied();
            if next.is_none() || matches!(next, Some(b' ' | b'\t')) {
                let key = line[..idx].trim();
                if key.is_empty() {
                    return None;
                }
                return Some((key, &line[idx + 1..]));
            }
        }
    }
    None
}

fn unquote_key(raw: &str) -> Result<String, String> {
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Ok(inner.replace("''", "'"));
    }
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        return unescape_double_quoted(inner);
    }
    Ok(raw.to_string())
}

fn is_yaml_null(val: &str) -> bool {
    matches!(val, "" | "~" | "null" | "Null" | "NULL")
}

/// Strip an unquoted YAML inline comment (`#` preceded by whitespace).
fn strip_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'#' && (idx == 0 || matches!(bytes[idx - 1], b' ' | b'\t')) {
            return s[..idx].trim_end_matches([' ', '\t']);
        }
    }
    s.trim_end_matches([' ', '\t'])
}

/// Consume indented lines or block sequence items following a `key:` line with no inline value.
/// Returns `Some(folded_text)` if the indented block is a plain multiline scalar, or `None`
/// if it is empty, a nested mapping, or a sequence.
fn parse_empty_or_nested(lines: &[&str], i: &mut usize) -> Result<Option<String>, String> {
    let start = *i;
    while *i < lines.len() {
        let line = lines[*i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            *i += 1;
            continue;
        }
        if line.starts_with([' ', '\t']) || line == "-" || line.starts_with("- ") {
            *i += 1;
            continue;
        }
        break;
    }

    let mut content_lines: Vec<&str> = Vec::new();
    for &line in &lines[start..*i] {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed == "-" || trimmed.starts_with("- ") || split_yaml_key_value(trimmed).is_some() {
            return Ok(None);
        }
        content_lines.push(strip_inline_comment(trimmed));
    }

    if content_lines.is_empty() {
        Ok(None)
    } else {
        let joined = content_lines.join(" ");
        if is_yaml_null(&joined) {
            Ok(None)
        } else {
            Ok(Some(joined))
        }
    }
}

fn skip_indented_block(lines: &[&str], i: &mut usize) {
    while *i < lines.len() {
        let line = lines[*i];
        if line.trim().is_empty() || line.starts_with([' ', '\t']) {
            *i += 1;
        } else {
            break;
        }
    }
}

/// Parse a YAML plain (unquoted) scalar, folding any indented continuation lines.
fn parse_plain_scalar(first: &str, lines: &[&str], i: &mut usize) -> String {
    let mut parts = vec![strip_inline_comment(first).to_string()];
    let mut pending_blanks = 0usize;

    while *i < lines.len() {
        let line = lines[*i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            pending_blanks += 1;
            *i += 1;
            continue;
        }
        if line.starts_with([' ', '\t']) {
            if !trimmed.starts_with('#') {
                if pending_blanks > 0 {
                    parts.push("\n".repeat(pending_blanks));
                } else {
                    parts.push(" ".to_string());
                }
                parts.push(strip_inline_comment(trimmed).to_string());
                pending_blanks = 0;
            }
            *i += 1;
        } else {
            break;
        }
    }

    parts.concat()
}

/// Parse a YAML single-quoted scalar (`'...'`, with `''` escaping `'`), across multiple lines if needed.
fn parse_single_quoted(first: &str, lines: &[&str], i: &mut usize) -> Result<String, String> {
    let mut out = String::new();
    let mut segment = &first[1..];
    loop {
        let bytes = segment.as_bytes();
        let mut idx = 0usize;
        while idx < bytes.len() {
            if bytes[idx] == b'\'' {
                if bytes.get(idx + 1) == Some(&b'\'') {
                    out.push('\'');
                    idx += 2;
                } else {
                    let trailing = segment[idx + 1..].trim();
                    if !trailing.is_empty() && !trailing.starts_with('#') {
                        return Err("unexpected characters after closing single quote".to_string());
                    }
                    return Ok(out);
                }
            } else {
                let ch = segment[idx..].chars().next().unwrap();
                out.push(ch);
                idx += ch.len_utf8();
            }
        }
        if *i >= lines.len() {
            return Err("unclosed single-quoted string in frontmatter".to_string());
        }
        let next = lines[*i].trim();
        *i += 1;
        if next.is_empty() {
            out.push('\n');
        } else {
            if !out.ends_with('\n') && !out.is_empty() {
                out.push(' ');
            }
            segment = next;
        }
    }
}

/// Parse a YAML double-quoted scalar (`"..."`), handling standard escapes and multi-line strings.
fn parse_double_quoted(first: &str, lines: &[&str], i: &mut usize) -> Result<String, String> {
    let mut raw = String::new();
    let mut segment = &first[1..];
    loop {
        let bytes = segment.as_bytes();
        let mut idx = 0usize;
        while idx < bytes.len() {
            if bytes[idx] == b'\\' {
                if idx + 1 < bytes.len() {
                    let ch = segment[idx + 1..].chars().next().unwrap();
                    raw.push('\\');
                    raw.push(ch);
                    idx += 1 + ch.len_utf8();
                } else {
                    // Trailing backslash escapes the line break (line continuation).
                    idx += 1;
                }
            } else if bytes[idx] == b'"' {
                let trailing = segment[idx + 1..].trim();
                if !trailing.is_empty() && !trailing.starts_with('#') {
                    return Err("unexpected characters after closing double quote".to_string());
                }
                return unescape_double_quoted(&raw);
            } else {
                let ch = segment[idx..].chars().next().unwrap();
                raw.push(ch);
                idx += ch.len_utf8();
            }
        }
        if *i >= lines.len() {
            return Err("unclosed double-quoted string in frontmatter".to_string());
        }
        let continued = segment.ends_with('\\');
        let next = lines[*i].trim();
        *i += 1;
        if !continued {
            if next.is_empty() {
                raw.push('\n');
            } else if !raw.ends_with('\n') && !raw.is_empty() {
                raw.push(' ');
            }
        }
        segment = next;
    }
}

fn unescape_double_quoted(raw: &str) -> Result<String, String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(esc) = chars.next() else {
            return Err("dangling escape in double-quoted string".to_string());
        };
        match esc {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '0' => out.push('\0'),
            ' ' => out.push(' '),
            'u' => {
                let hex: String = chars.by_ref().take(4).collect();
                if hex.len() != 4 {
                    return Err("incomplete \\uXXXX escape in frontmatter".to_string());
                }
                let code = u32::from_str_radix(&hex, 16)
                    .map_err(|_| "invalid \\uXXXX escape in frontmatter".to_string())?;
                let decoded = char::from_u32(code)
                    .ok_or_else(|| "invalid Unicode scalar in frontmatter".to_string())?;
                out.push(decoded);
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    Ok(out)
}

/// Parse a YAML block scalar (`|`, `|-`, `|+`, `>`, `>-`, `>+`, with optional indent indicator).
fn parse_block_scalar(header: &str, lines: &[&str], i: &mut usize) -> Result<String, String> {
    let mut chars = header.chars();
    let style = chars.next().unwrap();
    let folded = style == '>';
    let mut chomp = ' '; // clip by default
    let mut explicit_indent: Option<usize> = None;

    for ch in chars {
        match ch {
            '-' | '+' if chomp == ' ' => chomp = ch,
            '1'..='9' if explicit_indent.is_none() => {
                explicit_indent = Some((ch as u8 - b'0') as usize);
            }
            ' ' | '\t' => break,
            '#' => break,
            _ => return Err(format!("invalid block scalar header `{header}`")),
        }
    }
    // Verify nothing unexpected after header flags (only optional whitespace + `# comment`).
    let after_indicator = header[1..]
        .trim_start_matches(|c: char| matches!(c, '-' | '+' | '1'..='9'))
        .trim_start_matches([' ', '\t']);
    if !after_indicator.is_empty() && !after_indicator.starts_with('#') {
        return Err(format!("invalid block scalar header `{header}`"));
    }

    let start = *i;
    while *i < lines.len() {
        let line = lines[*i];
        if line.trim().is_empty() || line.starts_with(' ') {
            *i += 1;
        } else {
            break;
        }
    }
    let block = &lines[start..*i];
    let indent = explicit_indent.unwrap_or_else(|| {
        block
            .iter()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.bytes().take_while(|&b| b == b' ').count())
            .min()
            .unwrap_or(0)
    });

    let stripped: Vec<&str> = block
        .iter()
        .map(|line| {
            let spaces = line.bytes().take_while(|&b| b == b' ').count();
            let drop = spaces.min(indent);
            &line[drop..]
        })
        .collect();

    // Separate trailing blank lines for chomping.
    let content_end = stripped
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .map_or(0, |idx| idx + 1);
    let content = &stripped[..content_end];

    let mut out = String::new();
    if !folded {
        for (idx, line) in content.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(line);
        }
    } else {
        let mut prev_non_empty = false;
        let mut prev_more_indented = false;
        let mut blank_run = 0usize;
        for &line in content {
            if line.trim().is_empty() {
                blank_run += 1;
                continue;
            }
            let more_indented = line.starts_with([' ', '\t']);
            if prev_non_empty {
                if blank_run > 0 {
                    for _ in 0..blank_run {
                        out.push('\n');
                    }
                    if prev_more_indented || more_indented {
                        out.push('\n');
                    }
                } else if prev_more_indented || more_indented {
                    out.push('\n');
                } else {
                    out.push(' ');
                }
            }
            out.push_str(line);
            prev_non_empty = true;
            prev_more_indented = more_indented;
            blank_run = 0;
        }
    }

    match chomp {
        '-' => {}
        '+' => {
            if !content.is_empty() {
                out.push('\n');
            }
            for _ in content_end..stripped.len() {
                out.push('\n');
            }
        }
        _ => {
            if !content.is_empty() {
                out.push('\n');
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_skill(root: &Path, folder: &str, content: &str) -> PathBuf {
        let dir = root.join(folder);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("SKILL.md");
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn frontmatter_valid_variants_and_optional_fields() {
        let minimal = "\
---
name: pdf-processing
description: Extract text and tables from PDFs.
---

# Instructions
Use `scripts/extract.py`.
";
        let (name, desc) = parse_skill_frontmatter(minimal, "pdf-processing").unwrap();
        assert_eq!(name, "pdf-processing");
        assert_eq!(desc, "Extract text and tables from PDFs.");

        // Optional fields including nested `metadata.name` must not override top-level `name`.
        let with_optional = "\
---
name: code-review
description: \"Review PRs: catch bugs & style issues\" # inline comment
license: Apache-2.0
compatibility: Requires git
allowed-tools: Bash(git:*) Read
metadata:
  name: nested-should-not-win
  author: alice
  version: '1.0'
---
Body here.
";
        let (name, desc) = parse_skill_frontmatter(with_optional, "code-review").unwrap();
        assert_eq!(name, "code-review");
        assert_eq!(desc, "Review PRs: catch bugs & style issues");

        // Single-quoted, folded `>-`, literal `|`, and multiline plain scalars.
        let single = "---\nname: 'a-1'\ndescription: 'It''s a skill'\n---\n";
        assert_eq!(
            parse_skill_frontmatter(single, "a-1").unwrap(),
            ("a-1".into(), "It's a skill".into())
        );

        let folded = "\
---
name: deploy-app
description: >-
  Deploy the web service
  to staging or production.
---
Body
";
        assert_eq!(
            parse_skill_frontmatter(folded, "deploy-app").unwrap(),
            (
                "deploy-app".into(),
                "Deploy the web service to staging or production.".into()
            )
        );

        let literal = "\
---
name: lint-code
description: |
  Run linters.
  Report failures.
---
";
        assert_eq!(
            parse_skill_frontmatter(literal, "lint-code").unwrap(),
            ("lint-code".into(), "Run linters.\nReport failures.".into())
        );

        let multiline_plain = "\
---
name: docs-helper
description: Write clear documentation
  for public APIs.
---
";
        assert_eq!(
            parse_skill_frontmatter(multiline_plain, "docs-helper").unwrap(),
            (
                "docs-helper".into(),
                "Write clear documentation for public APIs.".into()
            )
        );

        // Unicode lowercase alphanumeric names are permitted by the Agent Skills spec.
        let unicode = "---\nname: café-技能\ndescription: Unicode skill name.\n---\n";
        assert_eq!(
            parse_skill_frontmatter(unicode, "café-技能").unwrap(),
            ("café-技能".into(), "Unicode skill name.".into())
        );
    }

    #[test]
    fn frontmatter_crlf_and_bom() {
        let crlf = "\u{feff}---\r\nname: crlf-skill\r\ndescription: Works on Windows.\r\n---\r\nLine 1\r\nLine 2\r\n";
        let (name, desc) = parse_skill_frontmatter(crlf, "crlf-skill").unwrap();
        assert_eq!(name, "crlf-skill");
        assert_eq!(desc, "Works on Windows.");
        let (_, body) = split_frontmatter(crlf).unwrap();
        assert_eq!(body, "Line 1\r\nLine 2\r\n");
    }

    #[test]
    fn frontmatter_rejects_missing_bad_or_unclosed() {
        // No frontmatter
        assert!(parse_skill_frontmatter("# Just markdown\n", "foo").is_err());
        // Unclosed frontmatter
        assert!(parse_skill_frontmatter("---\nname: foo\ndescription: bar\n", "foo").is_err());
        // Missing fields
        assert!(parse_skill_frontmatter("---\ndescription: only desc\n---\n", "foo").is_err());
        assert!(parse_skill_frontmatter("---\nname: foo\n---\n", "foo").is_err());
        assert!(parse_skill_frontmatter("---\nname: foo\ndescription:   \n---\n", "foo").is_err());
        assert!(parse_skill_frontmatter("---\nname: foo\ndescription: ~\n---\n", "foo").is_err());
        // Description too long (> 1024 chars)
        let long_desc = format!("---\nname: foo\ndescription: {}\n---\n", "a".repeat(1025));
        assert!(parse_skill_frontmatter(&long_desc, "foo").is_err());
        // Bad names
        for (bad_name, folder) in [
            ("Upper-Case", "Upper-Case"),
            ("has_underscore", "has_underscore"),
            ("has space", "has space"),
            ("\" has-space \"", "has-space"),
            ("-leading", "-leading"),
            ("trailing-", "trailing-"),
            ("double--hyphen", "double--hyphen"),
            ("slash/name", "slash/name"),
            (&"a".repeat(65), &"a".repeat(65)),
            ("valid-name", "different-folder"),
        ] {
            let content = format!("---\nname: {bad_name}\ndescription: Desc\n---\n");
            assert!(
                parse_skill_frontmatter(&content, folder).is_err(),
                "expected `{bad_name}` (folder `{folder}`) to be rejected"
            );
        }
    }

    #[test]
    fn discovery_precedence_duplicates_and_warnings() {
        let workspace = TempDir::new().unwrap();
        let home = TempDir::new().unwrap();

        // Precedence: .capy/skills > .agents/skills > .claude/skills > ~/.capy/skills
        write_skill(
            &workspace.path().join(".capy/skills"),
            "shared",
            "---\nname: shared\ndescription: From project .capy\n---\nBody\n",
        );
        write_skill(
            &workspace.path().join(".agents/skills"),
            "shared",
            "---\nname: shared\ndescription: From project .agents\n---\nBody\n",
        );
        write_skill(
            &workspace.path().join(".agents/skills"),
            "agents-only",
            "---\nname: agents-only\ndescription: From project .agents\n---\nBody\n",
        );
        write_skill(
            &workspace.path().join(".claude/skills"),
            "agents-only",
            "---\nname: agents-only\ndescription: From project .claude\n---\nBody\n",
        );
        write_skill(
            &workspace.path().join(".claude/skills"),
            "claude-only",
            "---\nname: claude-only\ndescription: From project .claude\n---\nBody\n",
        );
        write_skill(
            &home.path().join(".capy/skills"),
            "claude-only",
            "---\nname: claude-only\ndescription: From user home\n---\nBody\n",
        );
        write_skill(
            &home.path().join(".capy/skills"),
            "user-only",
            "---\nname: user-only\ndescription: From user home\n---\nBody\n",
        );
        // Invalid skill skipped with warning.
        write_skill(
            &home.path().join(".capy/skills"),
            "broken",
            "---\nname: broken\n---\nNo description\n",
        );
        // Non-skill entries should be silently ignored.
        fs::write(workspace.path().join(".capy/skills/README.md"), "hi").unwrap();
        fs::create_dir_all(workspace.path().join(".capy/skills/empty-folder")).unwrap();
        fs::create_dir_all(workspace.path().join(".capy/skills/.hidden")).unwrap();

        let catalog = SkillCatalog::discover(workspace.path(), Some(home.path()));
        let names: Vec<&str> = catalog.skills().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["agents-only", "claude-only", "shared", "user-only"]);

        assert_eq!(
            catalog.get("shared").unwrap().source,
            SkillSource::ProjectCapy
        );
        assert_eq!(
            catalog.get("shared").unwrap().description,
            "From project .capy"
        );
        assert_eq!(
            catalog.get("agents-only").unwrap().source,
            SkillSource::ProjectAgents
        );
        assert_eq!(
            catalog.get("claude-only").unwrap().source,
            SkillSource::ProjectClaude
        );
        assert_eq!(catalog.get("user-only").unwrap().source, SkillSource::User);

        // One single startup warning lists all duplicates and invalid skills.
        let warning = catalog.warning().expect("expected startup warning");
        assert!(warning.starts_with("⚠ Skipped 4 skill issue(s) at startup:"));
        assert!(warning.contains("duplicate skill `shared`"));
        assert!(warning.contains("duplicate skill `agents-only`"));
        assert!(warning.contains("duplicate skill `claude-only`"));
        assert!(warning.contains("missing required `description`"));
    }

    #[test]
    fn discovery_deduplicates_when_workspace_is_home() {
        let dir = TempDir::new().unwrap();
        write_skill(
            &dir.path().join(".capy/skills"),
            "solo",
            "---\nname: solo\ndescription: Only once.\n---\nBody\n",
        );
        let catalog = SkillCatalog::discover(dir.path(), Some(dir.path()));
        assert_eq!(catalog.skills().len(), 1);
        assert!(catalog.warning().is_none(), "{:?}", catalog.warning());
    }

    #[test]
    fn discovery_respects_count_and_size_caps() {
        let workspace = TempDir::new().unwrap();
        let skills_root = workspace.path().join(".capy/skills");
        for name in ["alpha", "beta", "gamma"] {
            write_skill(
                &skills_root,
                name,
                &format!("---\nname: {name}\ndescription: Skill {name}\n---\nBody\n"),
            );
        }
        write_skill(
            &skills_root,
            "too-big",
            &format!(
                "---\nname: too-big\ndescription: Big\n---\n{}\n",
                "x".repeat(2048)
            ),
        );

        let roots = [(SkillSource::ProjectCapy, skills_root)];
        let catalog = SkillCatalog::discover_from_roots(&roots, 2, 1024);
        let names: Vec<&str> = catalog.skills().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);
        let warning = catalog.warning().unwrap();
        assert!(warning.contains("exceeds 1 KiB limit"), "{warning}");
        assert!(
            warning.contains("skipped 1 extra skill(s) over the 2-skill limit"),
            "{warning}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn discovery_follows_symlinked_skill_directories() {
        use std::os::unix::fs::symlink;
        let workspace = TempDir::new().unwrap();
        let target = TempDir::new().unwrap();
        let real_skill = target.path().join("linked-skill");
        fs::create_dir_all(&real_skill).unwrap();
        fs::write(
            real_skill.join("SKILL.md"),
            "---\nname: linked-skill\ndescription: From symlink.\n---\nBody\n",
        )
        .unwrap();
        let root = workspace.path().join(".capy/skills");
        fs::create_dir_all(&root).unwrap();
        symlink(&real_skill, root.join("linked-skill")).unwrap();

        let catalog = SkillCatalog::discover(workspace.path(), None);
        assert_eq!(catalog.skills().len(), 1);
        assert_eq!(catalog.skills()[0].name, "linked-skill");
        assert!(catalog.warning().is_none());
    }

    #[test]
    fn prompt_section_is_sorted_stable_and_omits_bodies() {
        let empty = SkillCatalog::default();
        assert!(empty.render_prompt_section().is_none());

        let workspace = TempDir::new().unwrap();
        let root = workspace.path().join(".capy/skills");
        write_skill(
            &root,
            "zeta",
            "---\nname: zeta\ndescription: Handle <xml> & tags\n---\nSECRET_ZETA_BODY\n",
        );
        write_skill(
            &root,
            "alpha",
            "---\nname: alpha\ndescription: First skill\n---\nSECRET_ALPHA_BODY\n",
        );

        let catalog = SkillCatalog::discover(workspace.path(), None);
        let r1 = catalog.render_prompt_section().unwrap();
        let r2 = catalog.render_prompt_section().unwrap();
        assert_eq!(
            r1, r2,
            "prompt section must be byte-identical across renders"
        );

        let alpha_pos = r1.find("<name>alpha</name>").unwrap();
        let zeta_pos = r1.find("<name>zeta</name>").unwrap();
        assert!(alpha_pos < zeta_pos, "skills must be sorted by name");
        assert!(r1.contains("read_file"));
        assert!(r1.contains("Relative paths"));
        assert!(r1.contains(&root.join("alpha/SKILL.md").display().to_string()));
        assert!(r1.contains("<description>Handle &lt;xml&gt; &amp; tags</description>"));
        assert!(!r1.contains("SECRET_ALPHA_BODY"));
        assert!(!r1.contains("SECRET_ZETA_BODY"));
    }

    #[test]
    fn slash_invocation_builds_message_and_respects_builtins() {
        let workspace = TempDir::new().unwrap();
        let root = workspace.path().join(".capy/skills");
        write_skill(
            &root,
            "review",
            "---\r\nname: review\r\ndescription: Review code.\r\n---\r\n# Steps\r\nCheck `scripts/lint.sh`.\r\n",
        );
        write_skill(
            &root,
            "config",
            "---\nname: config\ndescription: Shadowed by builtin.\n---\nShould not run\n",
        );

        let catalog = SkillCatalog::discover(workspace.path(), None);
        let is_builtin = |name: &str| matches!(name, "/model" | "/effort" | "/config" | "/skills");

        // Built-in name wins even when a skill shares the name.
        assert!(parse_invocation("/config", &catalog, is_builtin).is_none());
        assert!(parse_invocation("/config extra", &catalog, is_builtin).is_none());
        // Unknown slash command is not a skill.
        assert!(parse_invocation("/unknown foo", &catalog, is_builtin).is_none());
        assert!(parse_invocation("hello /review", &catalog, is_builtin).is_none());

        // Without args
        let (skill, args) = parse_invocation("/review", &catalog, is_builtin).unwrap();
        assert_eq!(skill.name, "review");
        assert_eq!(args, None);
        let msg = load_invocation_message(skill, args).unwrap();
        assert!(msg.contains(&format!("dir=\"{}\"", skill.dir.display())));
        assert!(msg.contains(&format!(
            "Base directory for this skill: {}",
            skill.dir.display()
        )));
        assert!(msg.contains("# Steps\r\nCheck `scripts/lint.sh`."));
        assert!(!msg.contains("description: Review code."));
        assert!(msg.ends_with("</skill>"));

        // With args (including multiline)
        let (skill, args) = parse_invocation(
            "  /review src/main.rs\nfocus on errors  ",
            &catalog,
            is_builtin,
        )
        .unwrap();
        assert_eq!(args, Some("src/main.rs\nfocus on errors"));
        let msg = load_invocation_message(skill, args).unwrap();
        assert!(msg.ends_with("</skill>\n\nsrc/main.rs\nfocus on errors"));
    }

    #[test]
    fn truncate_description_collapses_whitespace_and_respects_unicode() {
        assert_eq!(truncate_description("short\n  text", 40), "short text");
        assert_eq!(truncate_description("abcdef", 6), "abcdef");
        assert_eq!(truncate_description("abcdefg", 6), "abcde…");
        // CJK chars are 2 display columns wide: limit=5 allows 2 chars (4 cols) + '…' (1 col) = 5 cols
        assert_eq!(truncate_description("一二三四", 5), "一二…");
    }
}
