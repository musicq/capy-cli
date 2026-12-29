//! The `[mcp_servers.NAME]` tables of ~/.capy/config.toml.
//!
//! Each entry is checked on its own: a bad one is skipped with a warning and the rest still start, and the
//! models in the same file are unaffected (the llm config only accepts the table and leaves it to this module).
//! Warnings name the server and the field, never a value: env values, headers and URLs can hold secrets.
//! A setting that capy doesn't know is left out, and the llm config names it with those of the rest of the file

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use reqwest::header::{HeaderName, HeaderValue};
use serde::Deserialize;

use crate::config_file::ConfigFile;

/// Whether a server's tool calls stop for the user's approval
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Approval {
    /// Every call goes through the approval panel. The default: an MCP tool can do anything
    #[default]
    Ask,
    /// Run without asking, for servers the user trusts
    Allow,
}

impl Approval {
    pub fn as_str(self) -> &'static str {
        match self {
            Approval::Ask => "ask",
            Approval::Allow => "allow",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Transport {
    /// Spawn `command` and speak JSON-RPC over its stdin/stdout
    Stdio {
        command: String,
        args: Vec<String>,
        /// Set in the child's environment, on top of the passed-through variables
        env: BTreeMap<String, String>,
        /// Variables copied from capy's environment when they are set
        env_vars: Vec<String>,
        cwd: Option<PathBuf>,
    },
    /// Streamable HTTP
    Http {
        url: String,
        headers: Vec<(String, String)>,
        /// Read the bearer token from this variable when connecting
        bearer_token_env: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ServerConfig {
    pub name: String,
    pub transport: Transport,
    pub approval: Approval,
    pub enabled: bool,
    /// Spawn/connect plus the initialize handshake and the tool list
    pub startup_timeout: Duration,
    /// One tools/call
    pub tool_timeout: Duration,
}

/// npx may download the package on first use, so allow more than a handshake needs
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    command: Option<String>,
    args: Option<Vec<String>>,
    env: Option<BTreeMap<String, String>>,
    env_vars: Option<Vec<String>>,
    cwd: Option<String>,
    url: Option<String>,
    headers: Option<BTreeMap<String, String>>,
    bearer_token_env: Option<String>,
    enabled: Option<bool>,
    approval: Option<Approval>,
    startup_timeout_sec: Option<u64>,
    tool_timeout_sec: Option<u64>,
}

/// The servers that passed validation, in name order, and one line per entry that didn't
#[derive(Debug, Default)]
pub struct Loaded {
    pub servers: Vec<ServerConfig>,
    pub warnings: Vec<String>,
}

/// Read the `mcp_servers` table out of the whole config file. A file that isn't valid TOML gives no servers and
/// no warning here: the model config already reports it
pub fn parse(text: &str) -> Loaded {
    let mut loaded = Loaded::default();
    let Ok(file) = ConfigFile::parse(text).and_then(|file| file.read::<toml::Table>()) else {
        return loaded;
    };
    let Some(table) = file.get("mcp_servers") else {
        return loaded;
    };
    let Some(table) = table.as_table() else {
        loaded
            .warnings
            .push("`mcp_servers` must be a table of `[mcp_servers.NAME]` entries".into());
        return loaded;
    };
    for (name, value) in table {
        match server(name, value) {
            Ok(server) => loaded.servers.push(server),
            Err(problem) => loaded.warnings.push(format!(
                "MCP server `{}`: {problem}, skipped",
                shown_name(name)
            )),
        }
    }
    loaded
}

/// A quoted TOML key can hold anything; only show it when it's a valid name
fn shown_name(name: &str) -> &str {
    if valid_server_name(name) {
        name
    } else {
        "(invalid name)"
    }
}

fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn server(name: &str, value: &toml::Value) -> Result<ServerConfig, String> {
    if !valid_server_name(name) {
        return Err("names may only use letters, digits, `_` and `-`".into());
    }
    let raw: Raw = value.clone().try_into().map_err(describe_error)?;
    let transport = match (raw.command, raw.url) {
        (Some(_), Some(_)) => return Err("set either `command` or `url`, not both".into()),
        (None, None) => return Err("needs `command` (stdio) or `url` (HTTP)".into()),
        (Some(command), None) => {
            if command.trim().is_empty() {
                return Err("`command` is empty".into());
            }
            for (field, set) in [
                ("headers", raw.headers.is_some()),
                ("bearer_token_env", raw.bearer_token_env.is_some()),
            ] {
                if set {
                    return Err(format!("`{field}` only applies to `url` servers"));
                }
            }
            let env = raw.env.unwrap_or_default();
            let env_vars = raw.env_vars.unwrap_or_default();
            for key in env.keys().chain(&env_vars) {
                if !valid_env_name(key) {
                    return Err("an environment variable name is empty or contains `=`".into());
                }
            }
            Transport::Stdio {
                command,
                args: raw.args.unwrap_or_default(),
                env,
                env_vars,
                cwd: raw.cwd.map(expand_home),
            }
        }
        (None, Some(url)) => {
            for (field, set) in [
                ("args", raw.args.is_some()),
                ("env", raw.env.is_some()),
                ("env_vars", raw.env_vars.is_some()),
                ("cwd", raw.cwd.is_some()),
            ] {
                if set {
                    return Err(format!("`{field}` only applies to `command` servers"));
                }
            }
            let parsed = reqwest::Url::parse(&url).map_err(|_| "`url` isn't a valid URL")?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err("`url` must start with http:// or https://".into());
            }
            let headers: Vec<_> = raw.headers.unwrap_or_default().into_iter().collect();
            for (key, value) in &headers {
                let Ok(header) = HeaderName::from_bytes(key.as_bytes()) else {
                    return Err("a header name isn't valid".into());
                };
                // The transport sets these itself and refuses to start with them
                if matches!(
                    header.as_str(),
                    "accept" | "mcp-session-id" | "last-event-id" | "mcp-protocol-version"
                ) {
                    return Err(format!("header `{header}` is set by capy"));
                }
                if HeaderValue::from_str(value).is_err() {
                    return Err(format!("the value of header `{header}` isn't valid"));
                }
            }
            let bearer_token_env = raw.bearer_token_env;
            if let Some(var) = &bearer_token_env {
                if !valid_env_name(var) {
                    return Err("`bearer_token_env` is empty or contains `=`".into());
                }
                if headers
                    .iter()
                    .any(|(key, _)| key.eq_ignore_ascii_case("authorization"))
                {
                    return Err(
                        "set `bearer_token_env` or an Authorization header, not both".into(),
                    );
                }
            }
            Transport::Http {
                url,
                headers,
                bearer_token_env,
            }
        }
    };
    let timeout = |field: &str, value: Option<u64>, default| match value {
        Some(0) => Err(format!("`{field}` must be at least 1")),
        Some(seconds) => Ok(Duration::from_secs(seconds)),
        None => Ok(default),
    };
    Ok(ServerConfig {
        name: name.to_string(),
        transport,
        approval: raw.approval.unwrap_or_default(),
        enabled: raw.enabled.unwrap_or(true),
        startup_timeout: timeout(
            "startup_timeout_sec",
            raw.startup_timeout_sec,
            DEFAULT_STARTUP_TIMEOUT,
        )?,
        tool_timeout: timeout(
            "tool_timeout_sec",
            raw.tool_timeout_sec,
            DEFAULT_TOOL_TIMEOUT,
        )?,
    })
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0'])
}

/// `~/x` relative to HOME, like a shell would; anything else as written
fn expand_home(path: String) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

/// serde's messages can quote the offending value ("invalid type: string \"ghp_…\""), so keep only
/// the kind of problem
fn describe_error(error: toml::de::Error) -> String {
    let message = error.message();
    if message.starts_with("unknown variant") {
        return "`approval` must be \"ask\" or \"allow\"".into();
    }
    if message.starts_with("invalid type") || message.starts_with("invalid value") {
        return "a field has the wrong type".into();
    }
    "invalid entry".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(text: &str) -> Result<ServerConfig, String> {
        let mut loaded = parse(text);
        match (loaded.servers.pop(), loaded.warnings.pop()) {
            (Some(server), None) => Ok(server),
            (None, Some(warning)) => Err(warning),
            other => panic!("expected one result, got {other:?}"),
        }
    }

    #[test]
    fn documented_examples_load() {
        let loaded = parse(
            r#"
model = "anthropic/claude-opus-5-5"

[mcp_servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_TOKEN = "SECRET" }
env_vars = ["HTTPS_PROXY"]
cwd = "~/work"
approval = "allow"
tool_timeout_sec = 300

[mcp_servers.docs]
url = "https://example.com/mcp"
bearer_token_env = "DOCS_TOKEN"
enabled = false

[mcp_servers.wiki]
url = "http://localhost:8080/mcp"
headers = { "X-Api-Key" = "SECRET" }
startup_timeout_sec = 5
"#,
        );
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let names: Vec<_> = loaded.servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["docs", "github", "wiki"]);
        let [docs, github, wiki] = &loaded.servers[..] else {
            unreachable!()
        };
        assert!(!docs.enabled);
        assert_eq!(docs.approval, Approval::Ask);
        assert_eq!(
            docs.transport,
            Transport::Http {
                url: "https://example.com/mcp".into(),
                headers: vec![],
                bearer_token_env: Some("DOCS_TOKEN".into()),
            }
        );
        assert_eq!(github.approval, Approval::Allow);
        assert_eq!(github.startup_timeout, DEFAULT_STARTUP_TIMEOUT);
        assert_eq!(github.tool_timeout, Duration::from_secs(300));
        let Transport::Stdio {
            command,
            args,
            env,
            env_vars,
            cwd,
        } = &github.transport
        else {
            panic!("github is stdio")
        };
        assert_eq!(command, "npx");
        assert_eq!(args.len(), 2);
        assert_eq!(env["GITHUB_TOKEN"], "SECRET");
        assert_eq!(env_vars, &["HTTPS_PROXY"]);
        if let Some(home) = std::env::var_os("HOME") {
            assert_eq!(
                cwd.as_deref(),
                Some(PathBuf::from(home).join("work").as_path())
            );
        }
        assert!(wiki.enabled);
        assert_eq!(wiki.startup_timeout, Duration::from_secs(5));
        assert_eq!(wiki.tool_timeout, DEFAULT_TOOL_TIMEOUT);
    }

    #[test]
    fn no_table_or_broken_file_means_no_servers_and_no_warning() {
        for text in ["", "model = \"x\"", "this is [not toml"] {
            let loaded = parse(text);
            assert!(loaded.servers.is_empty() && loaded.warnings.is_empty());
        }
        let loaded = parse("mcp_servers = 3");
        assert_eq!(loaded.warnings.len(), 1);
    }

    #[test]
    fn bad_entries_are_skipped_one_by_one_without_quoting_values() {
        let cases = [
            ("command = \"a\"\nurl = \"https://x\"", "not both"),
            ("args = [\"SECRET\"]", "needs `command`"),
            ("command = \" \"", "`command` is empty"),
            (
                "command = \"a\"\nheaders = { A = \"SECRET\" }",
                "`headers` only applies",
            ),
            (
                "command = \"a\"\nbearer_token_env = \"T\"",
                "`bearer_token_env` only",
            ),
            (
                "url = \"https://x\"\nenv = { A = \"SECRET\" }",
                "`env` only applies",
            ),
            (
                "url = \"https://x\"\nargs = [\"SECRET\"]",
                "`args` only applies",
            ),
            ("url = \"SECRET\"", "isn't a valid URL"),
            ("url = \"ftp://SECRET\"", "http:// or https://"),
            (
                "url = \"https://x\"\nheaders = { \"bad name\" = \"SECRET\" }",
                "header name",
            ),
            (
                "url = \"https://x\"\nheaders = { Accept = \"SECRET\" }",
                "set by capy",
            ),
            (
                "url = \"https://x\"\nheaders = { A = \"SECRET\\n\" }",
                "value of header `a`",
            ),
            (
                "url = \"https://x\"\nbearer_token_env = \"T\"\nheaders = { Authorization = \"SECRET\" }",
                "not both",
            ),
            (
                "command = \"a\"\nenv = { \"A=B\" = \"SECRET\" }",
                "variable name",
            ),
            ("command = \"a\"\nenabled = \"SECRET\"", "wrong type"),
            (
                "command = \"a\"\napproval = \"SECRET\"",
                "\"ask\" or \"allow\"",
            ),
            ("command = \"a\"\ntool_timeout_sec = 0", "at least 1"),
            ("command = \"a\"\nstartup_timeout_sec = -1", "wrong type"),
        ];
        for (body, expected) in cases {
            let text = format!("[mcp_servers.s]\n{body}\n\n[mcp_servers.ok]\ncommand = \"x\"\n");
            let loaded = parse(&text);
            assert_eq!(loaded.servers.len(), 1, "{body}");
            assert_eq!(loaded.servers[0].name, "ok");
            assert_eq!(loaded.warnings.len(), 1, "{body}");
            let warning = &loaded.warnings[0];
            assert!(warning.starts_with("MCP server `s`: "), "{warning}");
            assert!(warning.contains(expected), "{body}: {warning}");
            assert!(!warning.contains("SECRET"), "{warning}");
        }
    }

    #[test]
    fn every_known_setting_is_read() {
        #[derive(Deserialize)]
        struct File {
            #[serde(rename = "mcp_servers")]
            _servers: BTreeMap<String, Raw>,
        }
        crate::config_file::tests::reads_all::<File>("mcp_servers");
    }

    #[test]
    fn an_unknown_setting_doesnt_stop_its_server() {
        assert!(one("[mcp_servers.a]\ncommand = \"a\"\ncomand = \"b\"").is_ok());
    }

    #[test]
    fn server_names_must_be_plain() {
        assert!(one("[mcp_servers.my-server_2]\ncommand = \"a\"").is_ok());
        let warning = one("[mcp_servers.\"SECRET x\"]\ncommand = \"a\"").unwrap_err();
        assert!(warning.contains("(invalid name)") && !warning.contains("SECRET"));
    }
}
