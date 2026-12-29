//! MCP client: tools from the Model Context Protocol servers listed under `[mcp_servers.NAME]` in
//! ~/.capy/config.toml, offered to every model next to the built-in tools.
//!
//! - Startup: every enabled server connects in the background (spawn + initialize + tools/list, within its
//!   startup timeout), so a slow or broken server never holds up the UI. The UI hears about each result as a
//!   Notice and shows a toast; `/mcp` shows the state of all of them.
//! - The tool list: a server's tools join the list when it connects, as `mcp__<server>__<tool>`
//!   (names.rs). The agent takes the list once per turn, so a server that connects late adds its tools from the
//!   next message on. After that the list never changes: tools aren't removed when a server dies (calls fail
//!   instead) and `tools/list_changed` notifications are ignored, so the prompt cache survives the session.
//! - Calls: `approval = "ask"` (the default) sends every call through the approval panel. Each call has a
//!   timeout; cancelling the turn drops the request, which tells the server with notifications/cancelled.
//! - Exit: `shutdown` closes stdio servers the way the spec says (close stdin, then signals), within a bound.
//!
//! One global instance like the model registry: tools::run and the risk check are free functions and the set of
//! servers is fixed for the process. Tests build their own instances

mod config;
mod convert;
mod names;

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::{Peer, RoleClient, RunningService};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{ClientHandler, ServiceExt};
use serde_json::{Map, Value};
use tokio::io::AsyncBufReadExt;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::group;
use crate::info::{BREAK, code};
use crate::llm::{ToolCall, ToolResult, ToolSpec};
pub use config::{Approval, ServerConfig, Transport};

/// Passed to every stdio server; anything else must be listed in `env_vars` or set in `env`.
/// Starting from a clean environment keeps capy's own API keys away from third-party servers
const DEFAULT_ENV: &[&str] = &[
    "HOME",
    "LOGNAME",
    "PATH",
    "SHELL",
    "USER",
    "LANG",
    "LC_ALL",
    "TERM",
    "TMPDIR",
    "TZ",
    "__CF_USER_TEXT_ENCODING",
    // Windows
    "APPDATA",
    "COMSPEC",
    "LOCALAPPDATA",
    "PATHEXT",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERNAME",
    "USERPROFILE",
];
/// Give up on a server's tool list after this many pages
const MAX_LIST_PAGES: usize = 50;
/// How long exiting waits for stdio servers to stop on their own before killing them
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// Shown names and reasons are cut to this many characters
const MAX_REASON_CHARS: usize = 300;

static MCP: OnceLock<Mcp> = OnceLock::new();

/// What the UI hears while servers start
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    Connected { server: String, tools: usize },
    Failed { server: String, reason: String },
}

/// The result of start for the UI: the config warning to show once, and the connection notices
pub struct Started {
    pub warning: Option<String>,
    pub notices: Receiver<Notice>,
}

/// Read the config and start connecting on runtime. Only the first call does anything (tests build many
/// Apps); tests never read the real ~/.capy
pub fn start(runtime: &Handle) -> Started {
    let (tx, notices) = mpsc::channel();
    let mut warning = None;
    MCP.get_or_init(|| {
        let path = if cfg!(test) {
            None
        } else {
            crate::paths::Home::from_env().map(|home| home.config_file())
        };
        let mcp = Mcp::load(path.as_deref());
        warning = mcp.warning.clone();
        mcp.connect_all(runtime, tx);
        mcp
    });
    Started { warning, notices }
}

/// The names of the servers in this config file and whether each is on, and what is wrong with the others. For
/// `capy doctor`, so without anything else that is in there
pub fn configured(text: &str) -> (Vec<(String, bool)>, Vec<String>) {
    let config::Loaded { servers, warnings } = config::parse(text);
    let servers = servers.into_iter().map(|s| (s.name, s.enabled));
    (servers.collect(), warnings)
}

/// The global instance, empty before start
fn global() -> &'static Mcp {
    static EMPTY: OnceLock<Mcp> = OnceLock::new();
    MCP.get()
        .unwrap_or_else(|| EMPTY.get_or_init(|| Mcp::new(Vec::new(), None, String::new())))
}

/// Whether a tool name belongs to an MCP tool
pub fn is_mcp(name: &str) -> bool {
    name.starts_with(names::PREFIX)
}

/// The MCP tools for this turn's request
pub fn specs() -> Vec<ToolSpec> {
    global().specs()
}

pub async fn run(call: &ToolCall) -> ToolResult {
    global().call(call).await
}

/// Why this call stops for approval, None to run it straight away
pub fn approval_reason(name: &str) -> Option<&'static str> {
    global().approval_reason(name)
}

/// The tool row: `mcp github/create_issue  owner=me title=…`
pub fn describe(call: &ToolCall) -> String {
    global().describe(call)
}

/// The status after a successful call
pub fn summarize(result: &ToolResult) -> String {
    convert::summary(&result.content, result.images.len())
}

/// The approval panel shows the full arguments: the tool can do anything with them
pub fn preview(call: &ToolCall) -> String {
    match &call.arguments {
        Value::Object(map) if map.is_empty() => String::new(),
        Value::Null => String::new(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

/// `/mcp`: every configured server, its transport, state and approval mode. Never env values or headers
pub fn status() -> String {
    global().status()
}

/// Every configured server and how it is doing, for `daemon.status`
pub fn servers() -> Vec<crate::session::McpServer> {
    global().summaries()
}

/// Whether any server is still connecting, so the UI keeps waking up to show the result
pub fn connecting() -> bool {
    global().connecting()
}

/// Stop the servers before exiting. Call it on the runtime the servers run on
pub async fn shutdown() {
    global().shutdown().await
}

/// Kill the stdio servers without giving them time: for a process that has to end now
pub fn kill_all() {
    let servers = global().servers.iter();
    kill_groups(servers.filter_map(|server| *lock(&server.pid)));
}

/// Connect the servers again after `shutdown`, for a restart that didn't happen
pub fn restart(runtime: &Handle) {
    global().reconnect(runtime);
}

/// The client side of the handshake: capy's name and no optional capabilities (no sampling, roots...)
#[derive(Clone)]
struct Client;

impl ClientHandler for Client {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("capy", crate::proto::VERSION),
        )
    }
}

type Service = RunningService<RoleClient, Client>;

struct Mcp {
    servers: Vec<Arc<Server>>,
    /// Every tool listed so far. Only grows; see the module docs
    tools: ToolList,
    /// The config file warning, shown once at startup
    warning: Option<String>,
    /// For /mcp
    path: String,
    /// The connect tasks, aborted at shutdown if still running
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Kept for reconnect
    notices: OnceLock<Sender<Notice>>,
}

/// Shared with the connect tasks, which add each server's tools
type ToolList = Arc<Mutex<Vec<Arc<Tool>>>>;

struct Server {
    config: ServerConfig,
    /// Where it is in the config, to keep tools in config order
    index: usize,
    state: Mutex<State>,
    /// Kept for shutdown
    service: Mutex<Option<Service>>,
    /// The stdio child's process id (rmcp makes it a process group leader), for a last-resort kill. None: it is gone
    pid: Mutex<Option<u32>>,
}

enum State {
    Disabled,
    Connecting,
    Connected {
        peer: Peer<RoleClient>,
        tools: Vec<String>,
    },
    Failed(String),
}

struct Tool {
    /// The name the model sees
    name: String,
    /// `server/tool` for the UI
    title: String,
    /// The server's own name for it
    tool: String,
    description: String,
    schema: Value,
    server: Arc<Server>,
    /// Built once per tool: the approval event wants a &'static str, and tools live for the session anyway
    reason: &'static str,
}

/// A poisoned lock only means another thread panicked mid-update; the data is still usable for display
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Mcp {
    fn new(configs: Vec<ServerConfig>, warning: Option<String>, path: String) -> Self {
        let servers = configs
            .into_iter()
            .enumerate()
            .map(|(index, config)| {
                let state = if config.enabled {
                    State::Connecting
                } else {
                    State::Disabled
                };
                Arc::new(Server {
                    config,
                    index,
                    state: Mutex::new(state),
                    service: Mutex::new(None),
                    pid: Mutex::new(None),
                })
            })
            .collect();
        Self {
            servers,
            tools: ToolList::default(),
            warning,
            path,
            tasks: Mutex::new(Vec::new()),
            notices: OnceLock::new(),
        }
    }

    fn load(path: Option<&Path>) -> Self {
        let shown = crate::config_file::shown_path(path);
        // A missing or unreadable file: the model config already says so
        let text = path.and_then(|path| std::fs::read_to_string(path).ok());
        let loaded = config::parse(text.as_deref().unwrap_or(""));
        let warning = (!loaded.warnings.is_empty())
            .then(|| format!("⚠ {shown}: {}", loaded.warnings.join(". ")));
        Self::new(loaded.servers, warning, shown)
    }

    /// Start over: every enabled server connects again and lists its tools anew, under the same names
    fn reconnect(&self, runtime: &Handle) {
        let Some(notices) = self.notices.get() else {
            return;
        };
        lock(&self.tools).clear();
        for server in &self.servers {
            if server.config.enabled {
                *lock(&server.state) = State::Connecting;
            }
        }
        self.connect_all(runtime, notices.clone());
    }

    fn connect_all(&self, runtime: &Handle, notices: Sender<Notice>) {
        let _ = self.notices.set(notices.clone());
        let mut tasks = lock(&self.tasks);
        for server in &self.servers {
            if !server.config.enabled {
                continue;
            }
            let server = server.clone();
            let notices = notices.clone();
            let tools = self.tools.clone();
            tasks.push(runtime.spawn(async move {
                let notice = server.connect(&tools).await;
                let _ = notices.send(notice);
            }));
        }
    }

    fn specs(&self) -> Vec<ToolSpec> {
        let mut tools = lock(&self.tools).clone();
        // Config order, then the server's own order: the same list every run, whichever server answered first
        tools.sort_by_key(|tool| tool.server.index);
        tools
            .iter()
            .map(|tool| ToolSpec {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: tool.schema.clone(),
            })
            .collect()
    }

    fn tool(&self, name: &str) -> Option<Arc<Tool>> {
        lock(&self.tools)
            .iter()
            .find(|tool| tool.name == name)
            .cloned()
    }

    fn describe(&self, call: &ToolCall) -> String {
        let title = self
            .tool(&call.name)
            .map_or_else(|| call.name.clone(), |tool| tool.title.clone());
        let args = convert::short_args(&call.arguments);
        if args.is_empty() {
            format!("mcp {title}")
        } else {
            format!("mcp {title}  {args}")
        }
    }

    fn approval_reason(&self, name: &str) -> Option<&'static str> {
        let tool = self.tool(name)?;
        (tool.server.config.approval == Approval::Ask).then_some(tool.reason)
    }

    async fn call(&self, call: &ToolCall) -> ToolResult {
        let result = match self.tool(&call.name) {
            Some(tool) => tool.call(&call.arguments).await,
            None => Err(format!("no MCP tool named {}", call.name)),
        };
        match result {
            Ok(output) => ToolResult {
                call_id: call.id.clone(),
                content: output.text,
                is_error: output.is_error,
                images: output.images,
            },
            Err(message) => ToolResult {
                call_id: call.id.clone(),
                content: format!("Error: {message}"),
                is_error: true,
                images: Vec::new(),
            },
        }
    }

    fn connecting(&self) -> bool {
        self.servers
            .iter()
            .any(|server| matches!(*lock(&server.state), State::Connecting))
    }

    fn summaries(&self) -> Vec<crate::session::McpServer> {
        self.servers
            .iter()
            .map(|server| {
                let (state, error) = match &*lock(&server.state) {
                    State::Disabled => ("disabled", None),
                    State::Connecting => ("connecting", None),
                    State::Connected { peer, .. } if peer.is_transport_closed() => {
                        ("failed", Some("disconnected".to_string()))
                    }
                    State::Connected { .. } => ("connected", None),
                    State::Failed(reason) => ("failed", Some(reason.clone())),
                };
                crate::session::McpServer {
                    name: server.config.name.clone(),
                    state: state.to_string(),
                    error,
                }
            })
            .collect()
    }

    fn status(&self) -> String {
        if self.servers.is_empty() {
            return format!(
                "No MCP servers configured. Add `[mcp_servers.NAME]` tables to `{}`; see CONFIG.md.",
                self.path
            );
        }
        let mut text = format!("*Servers in {}*", code(&self.path));
        for server in &self.servers {
            let config = &server.config;
            let transport = match &config.transport {
                Transport::Stdio { command, .. } => {
                    format!("stdio {}", code(program_name(command)))
                }
                Transport::Http { url, .. } => format!("HTTP {}", code(&origin(url))),
            };
            // The state, and what there is to say about it on a line of its own
            let (state, more) = match &*lock(&server.state) {
                State::Disabled => ("*disabled*".to_string(), None),
                State::Connecting => ("connecting…".to_string(), None),
                State::Connected { peer, .. } if peer.is_transport_closed() => (
                    "**disconnected** (restart capy to reconnect)".to_string(),
                    None,
                ),
                State::Connected { tools, .. } => {
                    let n = tools.len();
                    let noun = if n == 1 { "tool" } else { "tools" };
                    let shown: Vec<_> = tools.iter().take(20).map(|tool| code(tool)).collect();
                    let more = n.saturating_sub(shown.len());
                    let more = if more > 0 {
                        format!(" and {more} more")
                    } else {
                        String::new()
                    };
                    let tools = (n > 0).then(|| format!("{}{more}", shown.join(", ")));
                    (format!("**connected**, {n} {noun}"), tools)
                }
                State::Failed(reason) => ("**failed**".to_string(), Some(code(reason))),
            };
            text.push_str(&format!(
                "\n\n**{}**  {state}{BREAK}*{transport} · approval: {}*",
                code(&config.name),
                config.approval.as_str()
            ));
            if let Some(more) = more {
                text.push_str(&format!("{BREAK}{more}"));
            }
        }
        text
    }

    async fn shutdown(&self) {
        // Still connecting: dropping the half-made connection kills the child (rmcp's drop guard)
        let tasks: Vec<_> = lock(&self.tasks).drain(..).collect();
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
        let mut closing = tokio::task::JoinSet::new();
        for server in &self.servers {
            let service = lock(&server.service).take();
            let server = server.clone();
            if let Some(mut service) = service {
                closing.spawn(async move {
                    let closed = service.close_with_timeout(SHUTDOWN_GRACE).await;
                    let mut pid = lock(&server.pid);
                    if !matches!(closed, Ok(Some(_))) {
                        kill_groups(*pid);
                    }
                    // Another process can get the id of one that is gone
                    *pid = None;
                });
            }
        }
        while closing.join_next().await.is_some() {}
        // Let the kill tasks spawned by dropped transports run before the runtime goes away
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

impl Server {
    /// Connect, list the tools, register them, and say how it went
    async fn connect(self: Arc<Self>, tools: &Mutex<Vec<Arc<Tool>>>) -> Notice {
        let name = self.config.name.clone();
        let timeout = self.config.startup_timeout;
        let result = match tokio::time::timeout(timeout, self.handshake()).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "no answer within {}s (startup_timeout_sec)",
                timeout.as_secs()
            )),
        };
        match result {
            Ok((service, listed)) => {
                let peer = service.peer().clone();
                let names = register(tools, &self, listed);
                let count = names.len();
                *lock(&self.service) = Some(service);
                *lock(&self.state) = State::Connected { peer, tools: names };
                Notice::Connected {
                    server: name,
                    tools: count,
                }
            }
            Err(reason) => {
                let reason = cut(&self.redact(&reason), MAX_REASON_CHARS);
                *lock(&self.pid) = None;
                *lock(&self.state) = State::Failed(reason.clone());
                Notice::Failed {
                    server: name,
                    reason,
                }
            }
        }
    }

    async fn handshake(&self) -> Result<(Service, Vec<rmcp::model::Tool>), String> {
        let service = match &self.config.transport {
            Transport::Stdio {
                command,
                args,
                env,
                env_vars,
                cwd,
            } => {
                let mut cmd = tokio::process::Command::new(command);
                cmd.args(args).env_clear();
                for var in DEFAULT_ENV
                    .iter()
                    .copied()
                    .chain(env_vars.iter().map(String::as_str))
                {
                    if let Some(value) = std::env::var_os(var) {
                        cmd.env(var, value);
                    }
                }
                cmd.envs(env);
                if let Some(cwd) = cwd {
                    cmd.current_dir(cwd);
                }
                // The server's log would draw over the TUI
                let server = TokioChildProcess::builder(cmd).stderr(Stdio::piped());
                // rmcp makes the pipes and starts it in this one call
                let (transport, stderr) = crate::start::alone(|| server.spawn())
                    .map_err(|e| format!("cannot start `{}`: {e}", program_name(command)))?;
                *lock(&self.pid) = transport.id();
                let last_line = Arc::new(Mutex::new(String::new()));
                if let Some(stderr) = stderr {
                    let last_line = last_line.clone();
                    tokio::spawn(async move {
                        let mut lines = tokio::io::BufReader::new(stderr).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            if !line.trim().is_empty() {
                                *lock(&last_line) = line;
                            }
                        }
                    });
                }
                match Client.serve(transport).await {
                    Ok(service) => service,
                    Err(e) => {
                        // Give the stderr reader a moment to catch the server's last words
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        let line = lock(&last_line).clone();
                        let line = cut(line.trim(), 200);
                        return Err(if line.is_empty() {
                            e.to_string()
                        } else {
                            format!("{e} (stderr: {line})")
                        });
                    }
                }
            }
            Transport::Http {
                url,
                headers,
                bearer_token_env,
            } => {
                let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str());
                if let Some(var) = bearer_token_env {
                    let token = std::env::var(var)
                        .map_err(|_| format!("environment variable {var} is not set"))?;
                    config = config.auth_header(token);
                }
                // Checked when loading
                let headers: HashMap<_, _> = headers
                    .iter()
                    .filter_map(|(key, value)| {
                        Some((
                            HeaderName::from_bytes(key.as_bytes()).ok()?,
                            HeaderValue::from_str(value).ok()?,
                        ))
                    })
                    .collect();
                config = config.custom_headers(headers);
                let transport = StreamableHttpClientTransport::from_config(config);
                Client.serve(transport).await.map_err(|e| e.to_string())?
            }
        };
        let listed = service
            .list_all_tools_with_max_pages(MAX_LIST_PAGES)
            .await
            .map_err(|e| format!("tools/list failed: {e}"))?;
        Ok((service, listed.items))
    }

    /// Error text from a transport can echo a URL or header; replace anything secret the config holds
    fn redact(&self, text: &str) -> String {
        let mut secrets: Vec<String> = Vec::new();
        match &self.config.transport {
            Transport::Stdio { env, .. } => secrets.extend(env.values().cloned()),
            Transport::Http {
                url,
                headers,
                bearer_token_env,
            } => {
                secrets.push(url.clone());
                secrets.extend(headers.iter().map(|(_, value)| value.clone()));
                if let Some(token) = bearer_token_env
                    .as_ref()
                    .and_then(|v| std::env::var(v).ok())
                {
                    secrets.push(token);
                }
            }
        }
        let mut text = text.to_string();
        // Longest first, so a value that contains another is replaced whole
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        for secret in secrets {
            // Short values ("1", "true") would mangle the message and aren't secrets
            if secret.len() >= 4 {
                text = text.replace(&secret, "***");
            }
        }
        text
    }
}

/// Add a server's tools under unique names. Returns the server's own names for /mcp
fn register(
    tools: &Mutex<Vec<Arc<Tool>>>,
    server: &Arc<Server>,
    listed: Vec<rmcp::model::Tool>,
) -> Vec<String> {
    let mut tools = lock(tools);
    let mut own_names = Vec::new();
    for listed in listed {
        let wire = serde_json::to_value(&listed).unwrap_or(Value::Null);
        let tool = wire["name"].as_str().unwrap_or("").to_string();
        let name = names::unique(names::exposed(&server.config.name, &tool), |taken| {
            tools.iter().any(|t| t.name == taken)
        });
        let title = format!("{}/{tool}", server.config.name);
        let description = ["description", "title"]
            .iter()
            .find_map(|key| wire[key].as_str().filter(|s| !s.trim().is_empty()))
            .map_or_else(
                || format!("The {tool} tool of the MCP server {}", server.config.name),
                str::to_string,
            );
        let reason = Box::leak(format!("MCP tool {title}").into_boxed_str());
        tools.push(Arc::new(Tool {
            name,
            title,
            tool: tool.clone(),
            description,
            schema: object_schema(wire.get("inputSchema")),
            server: server.clone(),
            reason,
        }));
        own_names.push(tool);
    }
    own_names
}

impl Tool {
    async fn call(&self, arguments: &Value) -> Result<convert::Output, String> {
        let peer = match &*lock(&self.server.state) {
            State::Connected { peer, .. } => peer.clone(),
            _ => {
                return Err(format!(
                    "MCP server {} is not connected",
                    self.server.config.name
                ));
            }
        };
        if peer.is_transport_closed() {
            return Err(format!(
                "MCP server {} has disconnected",
                self.server.config.name
            ));
        }
        let mut params = CallToolRequestParams::new(self.tool.clone());
        match arguments {
            Value::Object(map) => params = params.with_arguments(map.clone()),
            Value::Null => {}
            Value::String(raw) => return Err(format!("arguments are not valid JSON: {raw}")),
            _ => return Err("arguments must be a JSON object".into()),
        }
        let timeout = self.server.config.tool_timeout;
        // On timeout or a cancelled turn the request future is dropped, and rmcp tells the server
        match tokio::time::timeout(timeout, peer.call_tool(params)).await {
            Err(_) => Err(format!(
                "no result within {}s (tool_timeout_sec)",
                timeout.as_secs()
            )),
            Ok(Err(e)) => Err(self.server.redact(&e.to_string())),
            Ok(Ok(result)) => Ok(convert::convert(
                &serde_json::to_value(&result).unwrap_or(Value::Null),
            )),
        }
    }
}

/// Both APIs want an object schema. Servers sometimes send `{}` or leave out properties
fn object_schema(schema: Option<&Value>) -> Value {
    let mut schema = match schema {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    schema.insert("type".into(), "object".into());
    schema
        .entry("properties")
        .or_insert_with(|| Value::Object(Map::new()));
    Value::Object(schema)
}

/// Just the program for /mcp: arguments can carry tokens
fn program_name(command: &str) -> &str {
    Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(command)
}

/// scheme://host[:port] for /mcp: the path or query can carry a key
fn origin(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(url) => match (url.host_str(), url.port()) {
            (Some(host), Some(port)) => format!("{}://{host}:{port}", url.scheme()),
            (Some(host), None) => format!("{}://{host}", url.scheme()),
            _ => url.scheme().to_string(),
        },
        Err(_) => "(invalid URL)".into(),
    }
}

fn cut(text: &str, max: usize) -> String {
    let short: String = text.chars().take(max).collect();
    if short.len() < text.len() {
        format!("{short}…")
    } else {
        short
    }
}

/// Last resort when servers won't stop: kill their whole process groups. rmcp may have waited for one meanwhile. Then
/// that one gets no second signal
fn kill_groups(pids: impl IntoIterator<Item = u32>) {
    let groups: Vec<_> = pids.into_iter().filter_map(group::of).collect();
    for &group in &groups {
        group::kill(group);
    }
    group::kill_rest_within(&groups, group::REST);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Instant;

    use serde_json::json;

    use super::*;

    /// Built by `cargo test` along with the other targets (examples/fake_mcp_server.rs)
    fn fake_server() -> String {
        // The test binary sits somewhere below target/<profile>/ (deps/, or build/… with newer cargo);
        // examples are copied to target/<profile>/examples/
        let exe = std::env::current_exe().unwrap();
        let name = format!("examples/fake_mcp_server{}", std::env::consts::EXE_SUFFIX);
        let path = exe
            .ancestors()
            .map(|dir| dir.join(&name))
            .find(|path| path.is_file())
            .expect("fake_mcp_server is missing: run `cargo test` (it builds the examples)");
        path.display().to_string()
    }

    fn stdio(name: &str, command: &str, env: &[(&str, &str)]) -> ServerConfig {
        ServerConfig {
            name: name.into(),
            transport: Transport::Stdio {
                command: command.into(),
                args: Vec::new(),
                env: env
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<BTreeMap<_, _>>(),
                env_vars: Vec::new(),
                cwd: None,
            },
            approval: Approval::Ask,
            enabled: true,
            startup_timeout: Duration::from_secs(20),
            tool_timeout: Duration::from_secs(20),
        }
    }

    fn http(name: &str, url: &str) -> ServerConfig {
        ServerConfig {
            transport: Transport::Http {
                url: url.into(),
                headers: vec![("x-api-key".into(), "HEADERSECRET".into())],
                bearer_token_env: None,
            },
            startup_timeout: Duration::from_secs(5),
            ..stdio(name, "", &[])
        }
    }

    /// Start the servers and wait for every enabled one to report
    async fn started(configs: Vec<ServerConfig>) -> (Mcp, Vec<Notice>) {
        let enabled = configs.iter().filter(|c| c.enabled).count();
        let mcp = Mcp::new(configs, None, "test.toml".into());
        let (tx, rx) = mpsc::channel();
        mcp.connect_all(&Handle::current(), tx);
        let mut notices = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        while notices.len() < enabled {
            assert!(
                Instant::now() < deadline,
                "servers didn't report: {notices:?}"
            );
            match rx.try_recv() {
                Ok(notice) => notices.push(notice),
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
        assert!(!mcp.connecting());
        (mcp, notices)
    }

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: "c1".into(),
            name: name.into(),
            arguments,
        }
    }

    fn alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stdio_server_lists_tools_and_answers_calls() {
        // Two variables of this process outside the default list: one passed through, one not
        let extra: Vec<String> = std::env::vars()
            .map(|(key, _)| key)
            .filter(|key| !DEFAULT_ENV.contains(&key.as_str()))
            .take(2)
            .collect();
        let mut config = stdio("fake", &fake_server(), &[("FAKE_SET", "value-1234")]);
        if let Transport::Stdio { env_vars, .. } = &mut config.transport {
            env_vars.extend(extra.first().cloned());
        }
        let mut trusted = stdio("trusted", &fake_server(), &[]);
        trusted.approval = Approval::Allow;
        let (mcp, mut notices) = started(vec![config, trusted]).await;
        notices.sort_by_key(|n| format!("{n:?}"));
        assert_eq!(
            notices,
            [
                Notice::Connected {
                    server: "fake".into(),
                    tools: 6
                },
                Notice::Connected {
                    server: "trusted".into(),
                    tools: 6
                },
            ]
        );

        // Config order, sanitized names, object schemas, the server's descriptions
        let specs = mcp.specs();
        let names: Vec<_> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            &names[..6],
            [
                "mcp__fake__echo",
                "mcp__fake__fail",
                "mcp__fake__picture",
                "mcp__fake__env",
                "mcp__fake__slow",
                "mcp__fake__dotted_name",
            ]
        );
        assert_eq!(names[6], "mcp__trusted__echo");
        assert_eq!(specs[0].description, "Echo the text back");
        assert_eq!(specs[0].parameters["required"], json!(["text"]));
        assert_eq!(
            specs[4].parameters,
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(
            specs[5].description,
            "The dotted.name tool of the MCP server fake"
        );

        // Approval: ask by default, allow when configured
        assert_eq!(
            mcp.approval_reason("mcp__fake__echo"),
            Some("MCP tool fake/echo")
        );
        assert_eq!(mcp.approval_reason("mcp__trusted__echo"), None);
        assert_eq!(mcp.approval_reason("mcp__nobody__echo"), None);

        let echo = call("mcp__fake__echo", json!({"text": "hi there"}));
        assert_eq!(mcp.describe(&echo), "mcp fake/echo  text=hi there");
        let result = mcp.call(&echo).await;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "echo: hi there");
        assert_eq!(result.call_id, "c1");
        assert_eq!(summarize(&result), "1 line");

        let result = mcp.call(&call("mcp__fake__fail", json!({}))).await;
        assert!(result.is_error);
        assert_eq!(result.content, "it broke");

        let result = mcp.call(&call("mcp__fake__picture", Value::Null)).await;
        assert_eq!(result.content, "a picture");
        assert_eq!(result.images.len(), 1);
        assert_eq!(result.images[0].mime, "image/png");
        assert_eq!(summarize(&result), "1 line, 1 image");

        // A clean environment: defaults, env_vars, env; nothing else of capy's
        let mut asked = vec!["PATH".to_string(), "FAKE_SET".to_string()];
        asked.extend(extra.iter().cloned());
        let result = mcp
            .call(&call("mcp__fake__env", json!({"names": asked})))
            .await;
        let lines: Vec<_> = result.content.lines().collect();
        assert!(lines[0].starts_with("PATH="), "{lines:?}");
        assert_eq!(lines[1], "FAKE_SET=value-1234");
        if let [passed, kept] = &extra[..] {
            assert!(lines[2].starts_with(&format!("{passed}=")), "{lines:?}");
            assert_eq!(lines[3], format!("{kept} unset"));
        }

        for (bad, expected) in [
            (
                call("mcp__fake__nope", json!({})),
                "Error: no MCP tool named",
            ),
            (
                call("mcp__fake__echo", json!("{\"text\":")),
                "Error: arguments are not valid JSON",
            ),
            (
                call("mcp__fake__echo", json!([1])),
                "Error: arguments must be",
            ),
        ] {
            let result = mcp.call(&bad).await;
            assert!(
                result.is_error && result.content.starts_with(expected),
                "{}",
                result.content
            );
        }

        let status = mcp.status();
        assert!(
            status.contains("**`fake`**  **connected**, 6 tools  \n*stdio `fake_mcp_server"),
            "{status}"
        );
        assert!(status.contains("`echo`, `fail`, `picture`, `env`, `slow`, `dotted.name`"));
        assert!(status.contains("approval: ask") && status.contains("approval: allow"));
        assert!(!status.contains("value-1234"));

        // Exit stops the servers
        let pids: Vec<u32> = mcp
            .servers
            .iter()
            .map(|server| lock(&server.pid).expect("a stdio pid"))
            .collect();
        assert!(pids.iter().all(|&pid| alive(pid)));
        mcp.shutdown().await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while pids.iter().any(|&pid| alive(pid)) {
            assert!(Instant::now() < deadline, "servers still running");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let result = mcp.call(&echo).await;
        assert!(result.is_error, "{}", result.content);

        // A restart that didn't happen connects them again: the same tools, once
        mcp.reconnect(&Handle::current());
        assert!(mcp.connecting());
        let deadline = Instant::now() + Duration::from_secs(30);
        while mcp.connecting() {
            assert!(Instant::now() < deadline, "servers didn't come back");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let again: Vec<_> = mcp.specs().into_iter().map(|s| s.name).collect();
        assert_eq!(again, names);
        let result = mcp.call(&echo).await;
        assert_eq!(result.content, "echo: hi there");
        mcp.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn slow_calls_time_out_and_cancelling_leaves_the_server_usable() {
        let mut config = stdio("fake", &fake_server(), &[]);
        config.tool_timeout = Duration::from_secs(1);
        let (mcp, _) = started(vec![config]).await;
        let mcp = Arc::new(mcp);

        let result = mcp.call(&call("mcp__fake__slow", json!({}))).await;
        assert!(result.is_error);
        assert!(
            result.content.contains("no result within 1s"),
            "{}",
            result.content
        );

        // A cancelled turn drops the call midway, like App::cancel aborting the agent task
        let task = tokio::spawn({
            let mcp = mcp.clone();
            async move { mcp.call(&call("mcp__fake__slow", json!({}))).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());

        let result = mcp
            .call(&call("mcp__fake__echo", json!({"text": "still here"})))
            .await;
        assert_eq!(result.content, "echo: still here");
        mcp.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn broken_servers_fail_without_breaking_anything() {
        let mut stuck = stdio("stuck", "sleep", &[]);
        if let Transport::Stdio { args, .. } = &mut stuck.transport {
            args.push("30".into());
        }
        stuck.startup_timeout = Duration::from_secs(1);
        let mut off = stdio("off", "never-run", &[]);
        off.enabled = false;
        let mut no_token = http("notoken", "http://127.0.0.1:9/mcp");
        if let Transport::Http {
            bearer_token_env, ..
        } = &mut no_token.transport
        {
            *bearer_token_env = Some("CAPY_TEST_SURELY_UNSET_TOKEN".into());
        }
        let configs = vec![
            stdio("exits", &fake_server(), &[("FAKE_MCP_EXIT", "1")]),
            stdio("missing", "/nonexistent/capy-no-such-server", &[]),
            stuck,
            off,
            // Loopback port 9 (discard) refuses connections; no network needed
            http("refused", "http://127.0.0.1:9/mcp?key=URLSECRET"),
            no_token,
        ];
        let (mcp, notices) = started(configs).await;
        let reason = |server: &str| {
            notices
                .iter()
                .find_map(|notice| match notice {
                    Notice::Failed { server: s, reason } if s == server => Some(reason.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{server} should fail: {notices:?}"))
        };
        assert!(
            reason("exits").contains("stderr: fake: told to exit"),
            "{}",
            reason("exits")
        );
        assert!(reason("missing").starts_with("cannot start `capy-no-such-server`"));
        assert_eq!(reason("stuck"), "no answer within 1s (startup_timeout_sec)");
        assert!(
            !reason("refused").contains("URLSECRET"),
            "{}",
            reason("refused")
        );
        assert!(!reason("refused").contains("HEADERSECRET"));
        assert_eq!(
            reason("notoken"),
            "environment variable CAPY_TEST_SURELY_UNSET_TOKEN is not set"
        );
        assert!(mcp.specs().is_empty());

        let status = mcp.status();
        assert!(
            status.contains("**`off`**  *disabled*  \n*stdio `never-run` · approval: ask*"),
            "{status}"
        );
        assert!(status.contains(
            "**`refused`**  **failed**  \n*HTTP `http://127.0.0.1:9` · approval: ask*  \n`"
        ));
        assert!(status.contains(
            "**`stuck`**  **failed**  \n*stdio `sleep` · approval: ask*  \n`no answer within 1s"
        ));
        for secret in ["URLSECRET", "HEADERSECRET", "/mcp"] {
            assert!(!status.contains(secret), "{status}");
        }
        mcp.shutdown().await;
    }

    #[test]
    fn no_servers_and_config_warnings() {
        let mcp = Mcp::new(Vec::new(), None, "~/.capy/config.toml".into());
        assert!(mcp.status().starts_with("No MCP servers configured"));
        assert!(mcp.specs().is_empty() && !mcp.connecting());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[mcp_servers.a]\ncommand = \"x\"\nurl = \"https://SECRET\"\n[mcp_servers.b]\ncommand = \"y\"\n",
        )
        .unwrap();
        let mcp = Mcp::load(Some(&path));
        let warning = mcp.warning.clone().unwrap();
        assert!(warning.starts_with("⚠ ") && warning.contains("MCP server `a`"));
        assert!(!warning.contains("SECRET"));
        assert_eq!(mcp.servers.len(), 1);
        assert!(
            Mcp::load(Some(&dir.path().join("missing.toml")))
                .warning
                .is_none()
        );
    }

    #[test]
    fn the_documented_example_loads() {
        let example = include_str!("../CONFIG.md")
            .split_once("## MCP servers")
            .unwrap()
            .1
            .split_once("```toml\n")
            .unwrap()
            .1
            .split_once("```")
            .unwrap()
            .0;
        let loaded = config::parse(example);
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.servers.len(), 2);
    }

    #[test]
    fn schemas_become_objects_and_previews_show_arguments() {
        assert_eq!(
            object_schema(Some(&json!({"type": "object", "properties": {"a": {}}}))),
            json!({"type": "object", "properties": {"a": {}}})
        );
        assert_eq!(
            object_schema(None),
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(
            object_schema(Some(&json!(true))),
            json!({"type": "object", "properties": {}})
        );
        assert_eq!(preview(&call("mcp__a__b", json!({}))), "");
        assert_eq!(
            preview(&call("mcp__a__b", json!({"q": "x"}))),
            "{\n  \"q\": \"x\"\n}"
        );
        assert_eq!(
            origin("https://u:p@example.com/a?b=c"),
            "https://example.com"
        );
        assert_eq!(origin("http://localhost:8080/mcp"), "http://localhost:8080");
        assert_eq!(program_name("/usr/local/bin/npx"), "npx");
    }
}
