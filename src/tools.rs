//! The tools the agent can use.
//!
//! One file per tool, each providing spec() (tells the model what it does and what its arguments look like) and run();
//! tools that change things also have preview() (shows the user what will happen when a call stops for approval).
//! Which calls stop for approval is decided in risk.rs.
//! Dispatch here is a match on the name rather than trait + dyn: there are only a few tools,
//! so you can see them all at a glance; and run is an async fn, which would hit the "async fn can't be dyn" problem in a dyn trait

mod access;
mod agent;
mod bash;
mod check;
mod edit_file;
mod glob;
mod grep;
mod ls;
mod parts;
mod read_file;
mod risk;
mod task;
mod web;
mod web_fetch;
mod web_search;
mod write_file;

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use ignore::WalkBuilder;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::llm::{Model, REGISTRY, Registry, ToolCall, ToolResult, ToolSpec};
use crate::mcp;
use crate::sandbox::{Closed, Plan, Sandbox, hooks, notes};
use crate::tasks::Tasks;
use crate::undo::recorder::Steps;
pub use access::{
    Request as AccessRequest, TOOL as ACCESS, for_file, parse as parse_access,
    reason as access_reason,
};
pub use agent::{
    GUIDE as AGENT_GUIDE, NAME as AGENT, parse as parse_agent, started as agent_started,
};
pub use bash::{ended, in_background};
pub use check::{Check, Ended, only_reads};
pub use parts::Pipe;
#[cfg(test)]
use risk::risk;
pub use risk::{by_sandbox, risk_in_sandbox};

/// What the tools of a turn work with
#[derive(Clone)]
pub struct Host {
    /// The directory capy started in, where file edits may go without asking
    pub root: PathBuf,
    pub tasks: Tasks,
    pub kit: Kit,
    /// The model that calls them. A sub-agent has its own
    pub model: &'static Model,
    /// The title of the sub-agent whose turn this is
    pub agent: Option<String>,
    /// What the tools can reach
    pub sandbox: Sandbox,
    /// Who records what the tools do to files, for `/undo`. None: nobody
    pub steps: Option<Steps>,
}

/// Which tools a conversation has. Only these are offered, and only these run
#[derive(Clone, Copy)]
pub enum Kit {
    /// `capy -p`: no command goes on in the background, as nobody would hear of its end. Sub-agents do, because the turn
    /// waits for them
    Print(&'static Registry, &'static Model),
    /// A thread with a user. The models are for its sub-agents, the last one is its own
    Full(&'static Registry, &'static Model),
    /// A sub-agent that finds things out: it can't change a file or run a command
    Explore,
}

/// What [`Kit::Explore`] has. Nothing here may write, run a program or ask for approval
const EXPLORE: &[&str] = &["read_file", "ls", "glob", "grep", "web_search", "web_fetch"];

impl Kit {
    /// Whether a call of this name may run
    pub fn has(self, name: &str) -> bool {
        match self {
            Kit::Explore => EXPLORE.contains(&name),
            Kit::Print(..) => name != ACCESS,
            Kit::Full(..) => true,
        }
    }

    /// Whether commands can go on in the background
    pub fn background(self) -> bool {
        matches!(self, Kit::Full(..))
    }

    /// Whether there can be sub-agents: the models to choose from, and the conversation's own
    pub fn agents(self) -> Option<(&'static Registry, &'static Model)> {
        match self {
            Kit::Print(registry, model) | Kit::Full(registry, model) => Some((registry, model)),
            Kit::Explore => None,
        }
    }
}

#[cfg(test)]
impl Host {
    /// The tasks are stopped when the second part is dropped
    pub fn test(root: impl Into<PathBuf>) -> (Self, crate::tasks::News) {
        let (tasks, news) = Tasks::new(WORKSPACE_DIR);
        let host = Self {
            root: root.into(),
            tasks,
            kit: Kit::Full(&REGISTRY, REGISTRY.startup()),
            model: REGISTRY.startup(),
            agent: None,
            sandbox: Sandbox::none(),
            steps: None,
        };
        (host, news)
    }
}

/// The process stays in the launch directory. Use "." to keep tool output workspace-relative.
pub const WORKSPACE_DIR: &str = ".";

/// The tool list sent to the model: the built-in tools, the web tools (with a DeepSeek key), then the tools of
/// the connected MCP servers. A sub-agent has fewer. `closed`: there is something that the user could open
pub fn specs(web_enabled: bool, kit: Kit, closed: bool) -> Vec<ToolSpec> {
    let mut tools = vec![
        read_file::spec(),
        ls::spec(),
        glob::spec(),
        grep::spec(),
        edit_file::spec(),
        write_file::spec(),
        bash::spec(kit.background()),
    ];
    if let Some((registry, model)) = kit.agents() {
        tools.push(task::spec(kit.background()));
        tools.push(agent::spec(registry, model));
        if closed {
            tools.push(access::spec());
        }
    }
    if web_enabled {
        tools.extend([web_search::spec(), web_fetch::spec()]);
    }
    tools.extend(mcp::specs());
    tools.retain(|tool| kit.has(&tool.name));
    tools
}

/// The answer to a call of a tool that this conversation doesn't have
pub fn unknown(call: &ToolCall) -> ToolResult {
    ToolResult {
        call_id: call.id.clone(),
        content: format!("Error: no tool named {}", call.name),
        is_error: true,
        images: Vec::new(),
    }
}

/// Show at most this many lines in the approval preview
const PREVIEW_LINES: usize = 8;

/// Pre-flight dry run before asking the user for approval. Returns `Some(error ToolResult)` when a
/// call is guaranteed to fail so the user isn't prompted for a broken edit.
pub async fn check(call: &ToolCall, plan: &Plan) -> Option<ToolResult> {
    let result = match call.name.as_str() {
        "edit_file" => edit_file::check(&from_home(call, plan).arguments, plan).await,
        _ => return None,
    };
    result.err().map(|e| ToolResult {
        call_id: call.id.clone(),
        content: format!("Error: {e:#}"),
        is_error: true,
        images: Vec::new(),
    })
}

/// What to show the user when asking for approval
pub fn preview(call: &ToolCall) -> String {
    match call.name.as_str() {
        "write_file" => write_file::preview(&call.arguments),
        "edit_file" => edit_file::preview(&call.arguments),
        name if mcp::is_mcp(name) => mcp::preview(call),
        // The command itself is what's being approved. describe only shows the first 80 characters of the first line,
        // so multi-line or long commands are shown in full here
        "bash" => {
            let command = call.arguments.get("command").and_then(Value::as_str);
            match command {
                Some(command) if command.contains('\n') || command.chars().count() > 80 => {
                    command.to_string()
                }
                _ => String::new(),
            }
        }
        _ => String::new(),
    }
}

/// The first word in the row of a `request_access`
pub const ACCESS_ROW: &str = "access";

/// Run one tool call. Errors aren't returned upwards; they become an is_error result for the model, so it can adjust
pub async fn run(call: &ToolCall, host: &Host) -> ToolResult {
    if !host.kit.has(&call.name) {
        return unknown(call);
    }
    // MCP results can carry images, so they build their own ToolResult
    if mcp::is_mcp(&call.name) {
        return mcp::run(call).await;
    }
    let plan = &host.sandbox.plan();
    let call = &from_home(call, plan);
    let mut images = Vec::new();
    let result = match call.name.as_str() {
        "read_file" => {
            let read = read_file::run(&call.arguments, host.model, plan).await;
            read.map(|read| {
                images.extend(read.picture);
                read.text
            })
        }
        "ls" => ls::run(&call.arguments, plan).await,
        "glob" => glob::run(&call.arguments, plan).await,
        "grep" => grep::run(&call.arguments, plan).await,
        "edit_file" | "write_file" => change_file(call, host, plan).await,
        "bash" => command(call, host, plan).await,
        "task" => task::run(&call.arguments, host).await,
        "web_search" | "web_fetch" => match &REGISTRY.web {
            Some(api) if call.name == "web_search" => web_search::run(api, &call.arguments).await,
            Some(api) => web_fetch::run(api, &call.arguments).await,
            None => Err(anyhow::anyhow!("web tools need a DeepSeek API key")),
        },
        other => Err(anyhow::anyhow!("no tool named {other}")),
    };
    match result {
        Ok(content) => ToolResult {
            call_id: call.id.clone(),
            content,
            is_error: false,
            images,
        },
        Err(e) => ToolResult {
            call_id: call.id.clone(),
            content: format!("Error: {e:#}"),
            is_error: true,
            images: Vec::new(),
        },
    }
}

/// The call with a path in place of `~/…`: that is how notes about closed things and the user name it
fn from_home<'a>(call: &'a ToolCall, plan: &Plan) -> Cow<'a, ToolCall> {
    let files = matches!(
        call.name.as_str(),
        "read_file" | "ls" | "glob" | "grep" | "edit_file" | "write_file"
    );
    let path = call.arguments.get("path").and_then(Value::as_str);
    let Some(path) = path
        .filter(|_| files)
        .and_then(|path| plan.under_home(path))
    else {
        return Cow::Borrowed(call);
    };
    let mut call = call.clone();
    call.arguments["path"] = path.into();
    Cow::Owned(call)
}

/// Run a tool that changes a file, and record that. The user may stop the agent at any moment: once the step has begun it
/// goes on to its end, as writing can't be stopped in the middle anyway
async fn change_file(call: &ToolCall, host: &Host, plan: &Plan) -> anyhow::Result<String> {
    let step = match (&host.steps, call.arguments.get("path")) {
        // What is closed isn't read for the record either: the tool will refuse it
        (Some(steps), Some(Value::String(path))) if plan.check(Path::new(path), true).is_ok() => {
            steps.begin_file(&call.id, path).await
        }
        _ => None,
    };
    let (name, arguments) = (call.name.clone(), call.arguments.clone());
    let plan = plan.clone();
    let change = tokio::spawn(async move {
        let hooks = hooks::Watch::new(&plan);
        let done = match name.as_str() {
            "edit_file" => edit_file::run(&arguments, &plan).await,
            _ => write_file::run(&arguments, &plan).await,
        };
        drop(step);
        let notes = notes::changed(&hooks);
        done.map(|done| {
            notes
                .iter()
                .fold(done, |text, note| notes::added(text, note))
        })
    });
    change.await?
}

/// Run a command, and record what it changes. Its step ends when it does, when it goes on in the background, or when this is
/// dropped because the user stopped it
async fn command(call: &ToolCall, host: &Host, plan: &Plan) -> anyhow::Result<String> {
    let command = call.arguments.get("command").and_then(Value::as_str);
    let step = match (&host.steps, command) {
        // One that the sandbox doesn't let begin changes nothing
        (Some(steps), Some(command)) if by_sandbox(call, plan).is_none() => {
            let tasks = host.tasks.clone();
            let is_gone = Box::new(move || tasks.is_gone());
            let ran = crate::thread::journal::title_from(command);
            steps.begin_command(&call.id, &ran, is_gone).await
        }
        _ => None,
    };
    let result = bash::run(call, host, plan).await;
    if let Some(step) = step {
        step.end();
    }
    result
}

/// Empty searches and failed requests are free.
pub fn billed_web_call(call: &ToolCall, result: &ToolResult) -> bool {
    !result.is_error
        && match call.name.as_str() {
            "web_search" => result.content != web_search::EMPTY,
            "web_fetch" => true,
            _ => false,
        }
}

/// One line for the UI: which tool was called, on what
pub fn describe(call: &ToolCall) -> String {
    let arg = |key: &str| {
        call.arguments
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    let cwd = std::env::current_dir().ok();
    let path = call
        .arguments
        .get("path")
        .and_then(Value::as_str)
        .map(|path| match &cwd {
            Some(cwd) => display_path(path, cwd),
            None => path.to_string(),
        });
    let path = path.as_deref();
    match call.name.as_str() {
        "read_file" | "write_file" => format!("{}  {}", call.name, path.unwrap_or("")),
        "edit_file" => match edit_file::edit_count(&call.arguments) {
            Some(n) if n > 1 => format!("edit_file  {} ({n} edits)", path.unwrap_or("")),
            _ => format!("edit_file  {}", path.unwrap_or("")),
        },
        "ls" => format!("ls  {}", path.unwrap_or(WORKSPACE_DIR)),
        "grep" | "glob" => match path {
            Some(path) => format!("{}  {}  in {path}", call.name, arg("pattern")),
            None => format!("{}  {}", call.name, arg("pattern")),
        },
        // Multi-line commands show only the first line, long ones are cut
        "bash" | "web_search" | "web_fetch" => {
            let value = arg(match call.name.as_str() {
                "web_search" => "query",
                "web_fetch" => "url",
                _ => "command",
            });
            let first = value.lines().next().unwrap_or("");
            let short: String = first.chars().take(80).collect();
            let more = if short.len() < value.len() {
                " …"
            } else {
                ""
            };
            let background = match call.arguments.get("background") {
                Some(Value::Bool(true)) => " (background)",
                _ => "",
            };
            format!("{}  {short}{more}{background}", call.name)
        }
        "task" => task::describe(&call.arguments),
        AGENT => format!("agent  {}", agent::one_line(arg("title"))),
        ACCESS => format!("{ACCESS_ROW}  {}", agent::one_line(arg("what"))),
        name if mcp::is_mcp(name) => mcp::describe(call),
        other => other.to_string(),
    }
}

/// A path for a title: relative to the working directory when it's inside it (the model often passes absolute paths,
/// which push the interesting part off the row), otherwise as given. Display only; the tool still gets the original
fn display_path(path: &str, cwd: &std::path::Path) -> String {
    let full = std::path::Path::new(path);
    if !full.is_absolute() {
        return path.to_string();
    }
    match full.strip_prefix(cwd) {
        Ok(rest) if rest.as_os_str().is_empty() => ".".to_string(),
        Ok(rest) => rest.display().to_string(),
        Err(_) => path.to_string(),
    }
}

/// Result summary for the UI (the full result only goes to the model)
pub fn summarize(call: &ToolCall, result: &ToolResult) -> String {
    if let Some(note) = notes_of(call, result).first() {
        return note.row(call.name != "bash");
    }
    if result.is_error {
        let first = result.content.lines().next().unwrap_or("");
        let text = first.strip_prefix("Error: ").unwrap_or(first);
        if text.starts_with(notes::NOT_OPENED) {
            return notes::NOT_OPENED.to_string();
        }
        return format!("✗ {first}");
    }
    match call.name.as_str() {
        "read_file" if !result.images.is_empty() => read_file::picture_size(&result.content)
            .unwrap_or("1 image")
            .to_string(),
        // Every line of file content is "line number\tcontent"; the trailing note line doesn't count
        "read_file" => {
            let lines = result.content.lines().filter(|line| line.contains('\t'));
            match lines.count() {
                1 => "1 line".to_string(),
                n => format!("{n} lines"),
            }
        }
        "ls" | "glob" | "grep" => summarize_search(&call.name, &result.content),
        "edit_file" => edit_file::summarize(&result.content),
        "write_file" => "written".to_string(),
        "web_search" => web_search::summarize(&result.content),
        "web_fetch" => web_fetch::summarize(&result.content),
        // Command output only says how many lines; expand to see the content.
        // Kept short: the status sits after the title on the same row
        "bash" if let Some(id) = bash::task_number(&result.content) => {
            match bash::was_moved(&result.content) {
                true => format!("moved to background · task {id}"),
                false => format!("background task {id}"),
            }
        }
        "bash" => match result.content.trim_end().lines().count() {
            0 => "no output".to_string(),
            1 => "1 line".to_string(),
            n => format!("{n} lines"),
        },
        ACCESS => access::summarize(&result.content),
        AGENT => match agent::number(&result.content) {
            Some(id) => format!("started · agent {id}"),
            None => String::new(),
        },
        name if mcp::is_mcp(name) => mcp::summarize(result),
        _ => String::new(),
    }
}

/// What the sandbox kept from this call
pub fn notes_of(call: &ToolCall, result: &ToolResult) -> Vec<notes::Note> {
    match call.name.as_str() {
        "bash" => notes::parse(&result.content),
        "read_file" | "ls" | "glob" | "grep" | "edit_file" | "write_file" if result.is_error => {
            notes::parse(&result.content)
        }
        _ => Vec::new(),
    }
}

/// A skipped-path note can follow either a full result or a truncation note.
fn summarize_search(name: &str, content: &str) -> String {
    let mut lines = content.lines().rev().peekable();
    lines.next_if(|line| line.starts_with("(skipped "));
    let (singular, plural) = match name {
        "ls" if content.starts_with(ls::EMPTY) => return "0 entries".to_string(),
        "glob" if content.starts_with(glob::EMPTY) => return "no files".to_string(),
        "grep" if content.starts_with("No matches.") => return "no matches".to_string(),
        "ls" => ("entry", "entries"),
        "glob" => ("file", "files"),
        _ => ("match", "matches"),
    };
    let truncated = lines
        .next_if(|line| line.starts_with("... (showing ") || line.starts_with("... (stopped at "));
    match (lines.count(), truncated) {
        (n, Some(_)) => format!("{n}+ {plural}"),
        (1, None) => format!("1 {singular}"),
        (n, None) => format!("{n} {plural}"),
    }
}

/// Detailed content that is folded away and shown when expanded.
/// File edits show the full changed hunks, write_file shows its preview, and everything else shows the tool's output
pub fn detail(call: &ToolCall, result: &ToolResult) -> Option<String> {
    let detail = match call.name.as_str() {
        "edit_file" if !result.is_error => edit_file::detail(&call.arguments),
        "write_file" if !result.is_error => preview(call),
        _ => result.content.clone(),
    };
    (!detail.trim().is_empty()).then_some(detail)
}

/// Turn the JSON arguments into the tool's own argument struct. serde checks the fields and types,
/// so if the model got them wrong it gets an error saying what's wrong
fn parse_args<T: DeserializeOwned>(arguments: &Value) -> anyhow::Result<T> {
    if let Value::String(raw) = arguments {
        bail!("arguments are not valid JSON: {raw}");
    }
    serde_json::from_value(arguments.clone()).context("wrong argument format")
}

/// An unreadable root invalidates the whole search. Only errors below it can yield partial results.
fn check_readable_directory(root: &str) -> anyhow::Result<()> {
    std::fs::read_dir(root).with_context(|| format!("cannot read directory {root}"))?;
    Ok(())
}

/// The walker's entry filter doesn't apply to its root, which may itself alias a .git directory.
fn listing_walk(root: &str, hidden: bool, plan: &Plan) -> anyhow::Result<WalkBuilder> {
    let real = check_open(root, plan)?;
    let metadata = std::fs::metadata(root).with_context(|| format!("cannot access {root}"))?;
    if !metadata.is_dir() {
        bail!("{root} is not a directory");
    }
    let resolved = std::fs::canonicalize(root).with_context(|| format!("cannot resolve {root}"))?;
    if std::path::Path::new(root)
        .iter()
        .chain(resolved.iter())
        .any(|part| part.eq_ignore_ascii_case(".git"))
    {
        bail!("cannot list paths inside .git");
    }
    check_readable_directory(root)?;
    let mut walker = WalkBuilder::new(root);
    walker.hidden(!hidden);
    only_open(&mut walker, root, real, plan, |entry| {
        !entry.file_name().eq_ignore_ascii_case(".git")
    });
    Ok(walker)
}

/// The real path of a folder or file to look through, if it is open
fn check_open(root: &str, plan: &Plan) -> anyhow::Result<PathBuf> {
    Ok(plan.check(Path::new(root), false)?)
}

/// Leave out what is closed below `root`, whose real path is `real`. The walk doesn't follow links, so below that all
/// paths are real too
fn only_open(
    walker: &mut WalkBuilder,
    root: &str,
    real: PathBuf,
    plan: &Plan,
    also: impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static,
) {
    let (root, plan) = (PathBuf::from(root), plan.clone());
    walker.filter_entry(move |entry| {
        let inside = entry.path().strip_prefix(&root).unwrap_or(entry.path());
        also(entry) && plan.decide(&real.join(inside), false).is_ok()
    });
}

async fn read_text(path: &str, plan: &Plan) -> anyhow::Result<String> {
    let (path, plan) = (PathBuf::from(path), plan.clone());
    // Doesn't block the runtime's threads
    tokio::task::spawn_blocking(move || plan.read_text(&path)).await?
}

async fn write_file(path: &str, content: String, plan: &Plan) -> anyhow::Result<()> {
    let (path, plan) = (PathBuf::from(path), plan.clone());
    tokio::task::spawn_blocking(move || plan.write_file(&path, content.as_bytes())).await?
}

/// Say what failed, except when that is all the error is about
fn unless_closed(error: anyhow::Error, what: impl Fn() -> String) -> anyhow::Error {
    match error.is::<Closed>() {
        true => error,
        false => error.context(what()),
    }
}

fn empty_listing(message: &str, hidden: bool) -> String {
    let mut out = format!("{message} Skipped .git and entries ignored by .gitignore.");
    if !hidden {
        out.push_str(" Hidden entries were also skipped. Set hidden: true to include them.");
    }
    out
}

/// Keep partial results useful while telling the model when the search was incomplete.
fn with_skipped(mut out: String, skipped: usize) -> String {
    if skipped > 0 {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        let noun = if skipped == 1 { "path" } else { "paths" };
        out.push_str(&format!("(skipped {skipped} unreadable {noun})\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, path::PathBuf};

    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("capy-{name}-{}", std::process::id()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        async fn output(&self, name: &str, mut args: Value) -> String {
            args["path"] = json!(self.0);
            let call = ToolCall {
                id: String::new(),
                name: name.into(),
                arguments: args,
            };
            let result = run(&call, &Host::test(".").0).await;
            assert!(!result.is_error, "{}", result.content);
            result
                .content
                .replace(&format!("{}/", self.0.display()), "")
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[tokio::test]
    async fn globs_are_relative_and_bang_is_literal() {
        let tree = Tree::new("patterns");
        fs::create_dir_all(tree.0.join("a/b")).unwrap();
        for file in ["top.toml", "a/b/z.toml", "!draft"] {
            fs::write(tree.0.join(file), "").unwrap();
        }
        for pattern in ["*.toml", "/*.toml", "./*.toml"] {
            assert_eq!(
                tree.output("glob", json!({"pattern": pattern})).await,
                "top.toml\n"
            );
        }
        for pattern in ["**/*.toml", "/**/*.toml"] {
            let out = tree.output("glob", json!({"pattern": pattern})).await;
            assert!(out.lines().any(|line| line == "top.toml"));
            assert!(out.lines().any(|line| line == "a/b/z.toml"));
        }
        assert_eq!(
            tree.output("glob", json!({"pattern": "!draft"})).await,
            "!draft\n"
        );
    }

    #[tokio::test]
    async fn hidden_is_opt_in_and_keeps_ignore_rules() {
        let tree = Tree::new("hidden");
        fs::create_dir_all(tree.0.join(".git/objects")).unwrap();
        fs::create_dir(tree.0.join(".config")).unwrap();
        fs::write(tree.0.join(".gitignore"), "ignored.txt\n").unwrap();
        for file in ["ignored.txt", ".git/objects/private", ".config/item"] {
            fs::write(tree.0.join(file), "").unwrap();
        }
        let ls = tree.output("ls", json!({})).await;
        let glob = tree.output("glob", json!({"pattern": ".gitignore"})).await;
        for out in [&ls, &glob] {
            assert!(out.contains("hidden: true") && out.contains(".gitignore"));
        }
        assert_eq!(summarize_search("ls", &ls), "0 entries");
        assert_eq!(summarize_search("glob", &glob), "no files");
        assert_eq!(
            tree.output("ls", json!({"hidden": true})).await,
            ".config/\n.gitignore\n"
        );
        assert_eq!(
            tree.output("glob", json!({"pattern": ".gitignore", "hidden": true}))
                .await,
            ".gitignore\n"
        );
        let files = tree
            .output("glob", json!({"pattern": "**/*", "hidden": true}))
            .await;
        assert_eq!(files.lines().count(), 2);
        assert!(files.contains(".config/item") && files.contains(".gitignore"));
        let inside = tree.0.join(".git/objects");
        assert!(listing_walk(inside.to_str().unwrap(), true, &Plan::none()).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn classifies_links_without_recursing() {
        use std::os::unix::fs::symlink;
        let tree = Tree::new("links");
        fs::create_dir(tree.0.join("dir")).unwrap();
        fs::write(tree.0.join("dir/file"), "").unwrap();
        symlink("dir/file", tree.0.join("link")).unwrap();
        symlink("dir", tree.0.join("alias")).unwrap();
        symlink("missing", tree.0.join("broken")).unwrap();
        let ls = tree.output("ls", json!({})).await;
        assert_eq!(ls, "alias/\ndir/\nlink\n(skipped 1 unreadable path)\n");
        let glob = tree.output("glob", json!({"pattern": "**/*"})).await;
        assert_eq!(glob, "dir/file\nlink\n(skipped 1 unreadable path)\n");
        assert_eq!(summarize_search("glob", &glob), "2 files");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_directory_preserves_other_results() {
        use std::os::unix::fs::PermissionsExt;
        let tree = Tree::new("permissions");
        let locked = tree.0.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(tree.0.join("ok.txt"), "needle").unwrap();
        let original = fs::metadata(&locked).unwrap().permissions();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        // Privileged test runners may still be able to read a mode-000 directory.
        let restricted = fs::read_dir(&locked).is_err();
        let files = tree.output("glob", json!({"pattern": "**/*.txt"})).await;
        let matches = tree.output("grep", json!({"pattern": "needle"})).await;
        fs::set_permissions(&locked, original).unwrap();
        if restricted {
            assert_eq!(files, "ok.txt\n(skipped 1 unreadable path)\n");
            assert_eq!(matches, "ok.txt:1: needle\n(skipped 1 unreadable path)\n");
            assert_eq!(summarize_search("grep", &matches), "1 match");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unreadable_root_is_a_tool_error() {
        use std::os::unix::fs::PermissionsExt;
        let tree = Tree::new("unreadable-root");
        let root = &tree.0;
        let original = fs::metadata(root).unwrap().permissions();
        fs::set_permissions(root, fs::Permissions::from_mode(0o000)).unwrap();
        let denied = fs::read_dir(root).err();
        let mut results = Vec::new();
        for (name, arguments) in [
            ("ls", json!({"path": root})),
            ("glob", json!({"path": root, "pattern": "**/*"})),
            ("grep", json!({"path": root, "pattern": "needle"})),
        ] {
            let call = ToolCall {
                id: String::new(),
                name: name.into(),
                arguments,
            };
            results.push((name, run(&call, &Host::test(".").0).await));
        }
        fs::set_permissions(root, original).unwrap();
        // Some privileged runners can still open the directory.
        if let Some(error) = denied {
            let expected = format!("Error: cannot read directory {}: {error}", root.display());
            for (name, result) in results {
                assert!(result.is_error, "{name}: {}", result.content);
                assert_eq!(result.content, expected, "{name}");
            }
        }
    }

    #[tokio::test]
    async fn lists_and_finds_files_without_approval() {
        for (name, arguments, expected) in [
            ("ls", json!({}), "./src/"),
            ("ls", json!({"path": "src"}), "src/tools/"),
            ("glob", json!({"pattern": "**/*.rs"}), "./src/tools/ls.rs"),
        ] {
            let call = ToolCall {
                id: String::new(),
                name: name.into(),
                arguments,
            };
            assert_eq!(risk(&call, std::path::Path::new("/nowhere")), None);
            let result = run(&call, &Host::test(".").0).await;
            assert!(!result.is_error, "{}", result.content);
            assert!(result.content.lines().any(|line| line == expected));
            assert!(!result.content.contains("./target/"));
            if name == "ls" {
                assert!(!result.content.contains("src/tools/ls.rs"));
            }
        }
    }

    #[tokio::test]
    async fn edit_file_check_and_ui_hooks() {
        let tree = Tree::new("edit-check");
        let file = tree.0.join("sample.rs");
        fs::write(&file, "let a = 1;\nlet b = 2;\n").unwrap();

        let bad = ToolCall {
            id: "c1".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": file,
                "edits": [{"old_string": "missing", "new_string": "x"}]
            }),
        };
        let checked = check(&bad, &Plan::none())
            .await
            .expect("bad edit should fail dry run");
        let actual = run(&bad, &Host::test(".").0).await;
        assert!(checked.is_error);
        assert_eq!(checked.content, actual.content);
        assert_eq!(checked.call_id, "c1");

        let multi = ToolCall {
            id: "c2".into(),
            name: "edit_file".into(),
            arguments: json!({
                "path": file,
                "edits": [
                    {"old_string": "let a = 1;", "new_string": "let a = 10;"},
                    {"old_string": "let b = 2;", "new_string": "let b = 20;"},
                ]
            }),
        };
        assert!(check(&multi, &Plan::none()).await.is_none());
        // Dry run must not modify the file.
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "let a = 1;\nlet b = 2;\n"
        );
        assert!(describe(&multi).ends_with(" (2 edits)"));

        let res = run(&multi, &Host::test(".").0).await;
        assert!(!res.is_error, "{}", res.content);
        assert_eq!(summarize(&multi, &res), "edited (2 replacements)");
        let det = detail(&multi, &res).unwrap();
        assert!(det.contains("── edit 1/2 ──") && det.contains("── edit 2/2 ──"));
    }

    #[test]
    fn web_tools_require_a_key_and_only_results_cost_money() {
        // In capy -p nobody would hear of a background command's end
        let full = Kit::Full(&REGISTRY, REGISTRY.startup());
        let print = specs(false, Kit::Print(&REGISTRY, REGISTRY.startup()), true);
        for name in ["bash", "task"] {
            let spec = print.iter().find(|s| s.name == name).unwrap();
            let read = format!("{} {}", spec.description, spec.parameters);
            assert!(!read.contains("background"), "{read}");
        }
        assert!(
            !specs(false, full, false)
                .iter()
                .any(|s| s.name.starts_with("web_"))
        );
        for (name, args, title) in [
            ("web_search", json!({"query": "rust"}), "web_search  rust"),
            (
                "web_fetch",
                json!({"url": "https://example.org"}),
                "web_fetch  https://example.org",
            ),
        ] {
            assert!(specs(true, full, true).iter().any(|s| s.name == name));
            let call = ToolCall {
                id: "c".into(),
                name: name.into(),
                arguments: args,
            };
            assert_eq!(risk(&call, std::path::Path::new(".")), None);
            assert_eq!(describe(&call), title);
            let mut result = ToolResult {
                call_id: "c".into(),
                content: "ok".into(),
                is_error: false,
                images: Vec::new(),
            };
            assert!(billed_web_call(&call, &result));
            result.is_error = true;
            assert!(!billed_web_call(&call, &result));
            if name == "web_search" {
                result.is_error = false;
                result.content = web_search::EMPTY.into();
                assert!(!billed_web_call(&call, &result));
            }
        }
    }

    #[test]
    fn summaries_are_short() {
        let call = |name: &str| ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: json!({}),
        };
        let result = |content: &str, is_error| ToolResult {
            call_id: "c".into(),
            content: content.into(),
            is_error,
            images: Vec::new(),
        };
        let bash = call("bash");
        assert_eq!(summarize(&bash, &result("", false)), "no output");
        assert_eq!(summarize(&bash, &result("a\n", false)), "1 line");
        assert_eq!(summarize(&bash, &result("a\nb\nc", false)), "3 lines");
        let read = call("read_file");
        assert_eq!(summarize(&read, &result("1\ta\n2\tb", false)), "2 lines");
        assert_eq!(summarize(&bash, &result("boom\nmore", true)), "✗ boom");
    }

    #[test]
    fn titles_show_paths_relative_to_cwd() {
        let cwd = std::path::Path::new("/home/me/capy");
        assert_eq!(
            display_path("/home/me/capy/src/agent.rs", cwd),
            "src/agent.rs"
        );
        assert_eq!(display_path("/home/me/capy", cwd), ".");
        assert_eq!(display_path("/home/me/capy/", cwd), ".");
        // Outside, or only a name prefix in common, or already relative: unchanged
        assert_eq!(
            display_path("/home/me/other/a.rs", cwd),
            "/home/me/other/a.rs"
        );
        assert_eq!(
            display_path("/home/me/capyx/a.rs", cwd),
            "/home/me/capyx/a.rs"
        );
        assert_eq!(display_path("src/a.rs", cwd), "src/a.rs");

        // describe uses the real working directory
        let here = std::env::current_dir().unwrap();
        let call = |name: &str, arguments: Value| ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments,
        };
        let inside = here.join("src/agent.rs").display().to_string();
        assert_eq!(
            describe(&call("read_file", json!({"path": inside}))),
            "read_file  src/agent.rs"
        );
        assert_eq!(
            describe(&call(
                "grep",
                json!({"pattern": "fn", "path": here.display().to_string()})
            )),
            "grep  fn  in ."
        );
        assert_eq!(
            describe(&call("ls", json!({"path": "/definitely/elsewhere"}))),
            "ls  /definitely/elsewhere"
        );
    }

    #[test]
    fn a_sub_agent_that_explores_has_only_tools_that_read() {
        let names = |web| -> Vec<String> {
            let specs = specs(web, Kit::Explore, true);
            specs.into_iter().map(|spec| spec.name).collect()
        };
        assert_eq!(names(false), ["read_file", "ls", "glob", "grep"]);
        assert_eq!(names(true), EXPLORE);
        // None of them ever asks for approval
        for name in EXPLORE {
            let call = ToolCall {
                id: "c".into(),
                name: name.to_string(),
                arguments: json!({"path": "/etc/passwd", "pattern": "x", "url": "https://example.org"}),
            };
            assert!(risk(&call, std::path::Path::new("/tmp")).is_none());
        }
    }

    #[tokio::test]
    async fn what_a_kit_lacks_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("new.txt");
        let (mut host, _news) = Host::test(dir.path());
        host.kit = Kit::Explore;
        let path = file.to_str().unwrap();
        for (name, arguments) in [
            ("write_file", json!({"path": path, "content": "x"})),
            ("bash", json!({"command": format!("touch {path}")})),
            (
                "bash",
                json!({"command": format!("touch {path}"), "background": true}),
            ),
            (
                "edit_file",
                json!({"path": path, "edits": [{"old_string": "", "new_string": "x"}]}),
            ),
            ("task", json!({"action": "stop", "id": 1})),
            ("agent", json!({"title": "t", "prompt": "p"})),
            ("mcp__server__tool", json!({})),
            ("Read_File", json!({"path": path})),
        ] {
            let call = ToolCall {
                id: "c".into(),
                name: name.into(),
                arguments,
            };
            let result = run(&call, &host).await;
            assert!(result.is_error);
            assert_eq!(result.content, format!("Error: no tool named {name}"));
        }
        assert!(!file.exists());
        assert_eq!(host.tasks.last_id(), 0);
    }

    #[tokio::test]
    async fn each_kit_offers_what_it_runs_and_nothing_else() {
        let model = REGISTRY.startup();
        let names = |kit| -> Vec<String> {
            let specs = specs(true, kit, false);
            specs.into_iter().map(|spec| spec.name).collect()
        };
        let mut explore = names(Kit::Explore);
        explore.sort();
        assert_eq!(
            explore,
            ["glob", "grep", "ls", "read_file", "web_fetch", "web_search"]
        );
        let full = names(Kit::Full(&REGISTRY, model));
        assert!(full.contains(&"agent".to_string()) && full.contains(&"task".to_string()));
        let print = Kit::Print(&REGISTRY, model);
        assert_eq!(names(print), full);
        // Nobody could open something
        let closed = |kit| specs(true, kit, true).iter().any(|s| s.name == ACCESS);
        assert!(closed(Kit::Full(&REGISTRY, model)) && !closed(print));

        // Calling one anyway does nothing
        let (mut host, _news) = Host::test(".");
        host.kit = Kit::Explore;
        let dir = std::env::temp_dir().join(format!("capy-kit-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let file = dir.join("new");
        let write = format!("touch '{}'", file.display());
        for (name, arguments) in [
            ("write_file", json!({"path": file, "content": "x"})),
            ("bash", json!({"command": write})),
            ("bash", json!({"command": write, "background": true})),
            ("task", json!({"action": "stop", "id": 1})),
            ("agent", json!({"title": "x", "prompt": "y"})),
            ("mcp__files__write", json!({"path": file})),
            ("Bash", json!({"command": write})),
        ] {
            let call = ToolCall {
                id: "c".into(),
                name: name.into(),
                arguments,
            };
            let result = run(&call, &host).await;
            assert_eq!(result.content, format!("Error: no tool named {name}"));
            assert!(result.is_error);
        }
        assert!(!file.exists());
        fs::remove_dir(&dir).unwrap();
        host.kit = print;
        let call = ToolCall {
            id: "c".into(),
            name: ACCESS.into(),
            arguments: json!({"what": "/etc"}),
        };
        assert!(run(&call, &host).await.is_error);
    }
}
