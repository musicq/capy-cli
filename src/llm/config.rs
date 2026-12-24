//! Read the optional global configuration once. Loading never writes the file, even on error; the only write is
//! `Registry::save_choice`, which updates the `model` and `effort` lines when the user picks in `/model` or `/effort`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Result, bail, ensure};
use serde::Deserialize;

use super::http::WebApi;
use super::model::{self, Api, DEFAULT_MODEL, Model, Price};
use crate::info::{BREAK, code};
use crate::paths::Home;
use toml_edit::DocumentMut;

/// Own the entire table for the lifetime of the process. The UI and spawned tasks
/// can borrow &'static Model without leaking each string or locking on lookups.
pub static REGISTRY: LazyLock<Registry> = LazyLock::new(|| {
    let path = if cfg!(test) {
        None
    } else {
        Home::from_env().map(|home| home.config_file())
    };
    let mut registry = Registry::load(path.as_deref());
    // Never in unit tests, which must not depend on the developer's environment
    if !cfg!(test)
        && let Some(model) = super::scripted::from_env()
    {
        registry.add_scripted(model);
    }
    registry
});

/// Keep the effective settings and the result of loading them together so `/config`
/// can explain how this session started even if the file has since changed.
pub struct Registry {
    /// Shared by the model page and the adapters so every listed model can be selected.
    pub models: Vec<Model>,
    pub web: Option<WebApi>,
    /// Combine startup problems into one UI message that stays out of the model's history.
    pub warning: Option<String>,
    /// The model this session started with. A later pick is saved to the file for the next start, not here.
    startup: String,
    /// The startup model's effort from the file, already checked against the levels it offers.
    startup_effort: Option<&'static str>,
    /// Show where capy looked even when the user hasn't created the file yet.
    path: String,
    /// The file itself, for save_choice. None without a capy home (and in tests): nothing is saved
    file: Option<PathBuf>,
    /// Distinguish a missing file from one we found but couldn't use.
    status: &'static str,
    /// Whether to scan borrowed skill folders (`.agents/skills`, `.claude/skills`).
    external_skills: bool,
    /// `[threads]`: how conversations are kept on disk
    threads: ThreadsConfig,
    /// `[daemon]`: whether threads run in background processes
    daemon: DaemonConfig,
    /// `[compaction]`: when a long conversation is summarized
    compaction: CompactionConfig,
}

/// Read the whole file before applying any settings so a bad entry can't leave a partial configuration.
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Config {
    /// The initial provider/id. Omit it to keep capy's default. `/model` rewrites it.
    model: Option<String>,
    /// The initial model's thinking effort. Omit it to use the model's default. `/model` and `/effort` rewrite it.
    effort: Option<String>,
    /// Share a service's credentials and endpoint across all its models.
    providers: BTreeMap<String, Provider>,
    /// Apply additions and replacements in file order so the last definition of a name wins.
    models: Vec<Entry>,
    /// `[mcp_servers.NAME]` tables belong to crate::mcp, which checks them one by one,
    /// so a bad server entry can't take the models down with it.
    #[serde(rename = "mcp_servers")]
    _mcp_servers: Option<toml::Value>,
    /// `[update]` belongs to crate::update, which reads it on its own
    #[serde(rename = "update")]
    _update: Option<toml::Value>,
    /// Skill discovery settings (`[skills]`).
    skills: SkillsConfig,
    /// Thread storage settings (`[threads]`).
    threads: ThreadsConfig,
    /// Background process settings (`[daemon]`).
    daemon: DaemonConfig,
    /// When a long conversation is summarized (`[compaction]`).
    compaction: CompactionConfig,
}

/// Skill discovery settings under `[skills]`.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SkillsConfig {
    /// Also scan `.agents/skills` and `.claude/skills` (project and user). Default: true.
    external: bool,
}

/// Thread storage settings under `[threads]`.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ThreadsConfig {
    /// Delete threads with no activity for this many days when the TUI starts. 0 keeps everything. Default: 90.
    pub keep_days: u32,
    /// Write conversations to disk, so they can be resumed and recovered. Default: true.
    pub persist: bool,
}

impl Default for ThreadsConfig {
    fn default() -> Self {
        Self {
            keep_days: crate::thread::store::DEFAULT_KEEP_DAYS,
            persist: true,
        }
    }
}

/// Background process settings under `[daemon]`.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    /// Run each thread in a background process, so it goes on when the TUI quits. False: in the TUI itself. Default: true.
    pub enabled: bool,
    /// An idle background process becomes the capy version of its newest client. False: only when told to
    /// (`capy update --rollback`). Default: true.
    pub follow_updates: bool,
}

/// Settings under `[compaction]`.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CompactionConfig {
    /// Summarize the conversation when the model's context window is nearly full. False: only on `/compact`.
    /// Default: true.
    pub auto: bool,
    /// How full that is, in percent of the window. Default: 80.
    pub at: u8,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self { auto: true, at: 80 }
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            follow_updates: true,
        }
    }
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self { external: true }
    }
}

/// One `[providers.NAME]` table can also redirect built-ins without redefining their capabilities.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Provider {
    /// Override the built-in endpoint or give new models a common URL.
    base_url: Option<String>,
    /// Use this literal key first when the user chooses to store it in the file.
    api_key: Option<String>,
    /// Look here before the built-in variables so the key itself can stay outside the file.
    api_key_env: Option<String>,
}

/// Each `[[models]]` entry defines a complete model. Replacements start fresh
/// because a different endpoint may reject a built-in model's extensions.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    /// Select shared settings and supply the first part of the name used by `/model`.
    provider: String,
    /// Keep the service's exact model name, including any slashes it uses for routing.
    id: String,
    /// Choose the wire protocol explicitly since a provider name doesn't tell us which API it speaks.
    api: Api,
    /// Route just this model elsewhere when it needs a different endpoint.
    base_url: Option<String>,
    /// Override the provider's variable for this model. An inline provider key still wins.
    api_key_env: Option<String>,
    /// Cap the reply if the service needs a different limit from the adapter's default.
    max_tokens: Option<u32>,
    /// How many tokens fit, prompt and reply together. Without it capy shows no percentage and doesn't compact by itself.
    context_window: Option<u64>,
    /// Opt into the Messages effort control with this initial level.
    effort: Option<String>,
    /// Require an explicit opt-in before sending images to an unfamiliar model.
    vision: Option<bool>,
    /// Optional list prices in USD per million tokens, for the session cost estimate.
    price: Option<Price>,
}

struct BuiltConfig {
    models: Vec<Model>,
    web: Option<WebApi>,
    startup: Option<String>,
    effort: Option<String>,
    external_skills: bool,
    threads: ThreadsConfig,
    daemon: DaemonConfig,
    compaction: CompactionConfig,
}

impl Registry {
    /// Start from working defaults so a missing or invalid file can't prevent startup.
    /// Accept the path here so tests can use a temporary directory or skip file access entirely.
    pub fn load(path: Option<&Path>) -> Self {
        let mut models = model::builtins();
        let mut registry = Self {
            web: WebApi::resolve(deepseek(&mut models)),
            models,
            warning: None,
            startup: DEFAULT_MODEL.into(),
            startup_effort: None,
            path: path.map_or_else(|| "~/.capy/config.toml".into(), |p| p.display().to_string()),
            file: path.map(Path::to_path_buf),
            status: "no HOME or CAPY_HOME, not loaded",
            external_skills: true,
            threads: ThreadsConfig::default(),
            daemon: DaemonConfig::default(),
            compaction: CompactionConfig::default(),
        };
        let Some(path) = path else { return registry };
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                registry.status = "missing, not loaded";
                return registry;
            }
            Err(e) => {
                registry.status = "unreadable, not loaded";
                registry.warning = Some(format!(
                    "⚠ {}: cannot read file ({e}), using defaults",
                    registry.path
                ));
                return registry;
            }
        };
        let parsed = parse(&text);
        let mut warnings = Vec::new();
        match parsed.and_then(Config::build) {
            Ok(BuiltConfig {
                models,
                web,
                startup,
                effort,
                external_skills,
                threads,
                daemon,
                compaction,
            }) => {
                registry.models = models;
                registry.web = web;
                registry.external_skills = external_skills;
                registry.threads = threads;
                registry.daemon = daemon;
                registry.compaction = compaction;
                registry.status = "exists, loaded";
                if let Some(name) = startup {
                    if registry.find(&name).is_some() {
                        registry.startup = name;
                    } else {
                        warnings.push(format!("unknown model `{name}`, using `{DEFAULT_MODEL}`"));
                    }
                }
                if let Some(level) = effort {
                    let model = registry.startup();
                    match model.efforts.iter().copied().find(|&value| value == level) {
                        Some(level) => registry.startup_effort = Some(level),
                        None => warnings.push(format!(
                            "`{}` has no effort `{level}`, using its default",
                            model.name()
                        )),
                    }
                }
            }
            Err(e) => {
                registry.status = "exists, not loaded";
                warnings.push(format!("{e}, using defaults"));
            }
        }
        if !warnings.is_empty() {
            registry.warning = Some(format!("⚠ {}: {}", registry.path, warnings.join(". ")));
        }
        registry
    }

    /// Exactly these models
    #[cfg(test)]
    pub fn of(models: Vec<Model>) -> Self {
        let startup = models[0].name();
        Self {
            models,
            startup,
            ..Self::load(None)
        }
    }

    /// Add the test model from CAPY_TEST_LLM_SCRIPT and start with it: setting the variable means a test is
    /// driving capy, and the TUI has no flag to pick a model. The config's `model` and `effort` give way.
    pub(super) fn add_scripted(&mut self, model: Model) {
        self.startup = model.name();
        self.startup_effort = None;
        self.models.push(model);
    }

    /// Split provider/id only once because the API's own id can contain slashes.
    pub fn find(&self, name: &str) -> Option<&Model> {
        let (provider, id) = name.split_once('/')?;
        self.models
            .iter()
            .find(|m| m.provider == provider && m.id == id)
    }

    /// Loading already checked the name, so the UI always has a usable initial selection.
    pub fn startup(&self) -> &Model {
        self.find(&self.startup).expect("validated startup model")
    }

    /// The effort the file sets for the startup model. None = the model's default
    pub fn startup_effort(&self) -> Option<&'static str> {
        self.startup_effort
    }

    /// Whether external skill folders (`.agents/skills`, `.claude/skills`) are enabled in config.
    pub fn external_skills(&self) -> bool {
        self.external_skills
    }

    /// `[threads] keep_days` and `persist`
    pub fn threads(&self) -> ThreadsConfig {
        self.threads
    }

    /// `[compaction] auto` and `at`
    pub fn compaction(&self) -> CompactionConfig {
        self.compaction
    }

    /// `[daemon] enabled`
    pub fn daemon(&self) -> DaemonConfig {
        self.daemon
    }

    /// Remember a pick for the next start: set `model`, and `effort` when it differs from the model's default
    /// (otherwise remove it, so a later change to the default applies). The rest of the file, comments and
    /// formatting included, stays as it is. Without a file path (no capy home, tests) nothing is written
    pub fn save_choice(&self, model: &Model, effort: Option<&str>) -> Result<()> {
        // The test model only exists while its variable is set; don't make it the next start's model
        let Some(path) = self.file.as_ref().filter(|_| model.api != Api::Scripted) else {
            return Ok(());
        };
        let effort = effort.filter(|&level| Some(level) != model.effort);
        save_to(path, &model.name(), effort)
    }

    /// Group models that share an endpoint and key source to keep `/config` short.
    /// Show where credentials come from without printing keys or checking the ant session.
    pub fn describe(&self) -> String {
        let effort = self
            .startup_effort
            .map(|level| format!(" · {level}"))
            .unwrap_or_default();
        let web = match &self.web {
            Some(web) => format!(
                "on (DeepSeek, {}, {})",
                code(web.source()),
                code(&web.base_url)
            ),
            None => "off (missing DeepSeek key)".to_string(),
        };
        let threads = match self.threads {
            threads if !threads.persist => "not saved (`[threads] persist = false`)".to_string(),
            threads if threads.keep_days == 0 => "forever (`keep_days = 0`)".to_string(),
            threads => format!("{} days", threads.keep_days),
        };
        let mut facts = vec![
            (
                "Config file",
                format!("{} ({})", code(&self.path), self.status),
            ),
            ("Startup model", format!("{}{effort}", code(&self.startup))),
            ("Web tools", web),
            ("Threads kept", threads),
        ];
        let window = self.find(&self.startup).and_then(|m| m.context_window);
        let compaction = match (self.compaction, window) {
            (config, _) if !config.auto => "only `/compact` (`[compaction] auto = false`)".into(),
            (config, Some(window)) => {
                let window = crate::ui::usage_meter::format_count(window);
                format!("at {}% of the context window ({window} tokens)", config.at)
            }
            (config, None) => format!(
                "at {}% of the context window (unknown for the startup model: set `context_window`)",
                config.at
            ),
        };
        facts.push(("Compaction", compaction));
        if !self.external_skills {
            let why = "off (`.agents`, `.claude` disabled in config)";
            facts.push(("External skills", why.to_string()));
        }
        if !self.daemon.enabled {
            let why = "off (`[daemon] enabled = false`)";
            facts.push(("Background processes", why.to_string()));
        }
        let width = facts
            .iter()
            .map(|(label, _)| label.len())
            .max()
            .unwrap_or(0)
            + 2;
        let facts: Vec<String> = facts
            .into_iter()
            .map(|(label, fact)| format!("*{label}*{}{fact}", " ".repeat(width - label.len())))
            .collect();
        let mut text = facts.join(BREAK);
        // A provider may have different endpoints or key sources on individual models.
        let mut groups = BTreeMap::new();
        for model in &self.models {
            let source = model.key_source().unwrap_or_else(|| {
                if model.can_use_ant() {
                    "ant login (unchecked)"
                } else {
                    "missing"
                }
                .into()
            });
            groups
                .entry((&model.provider, &model.base_url, source))
                .or_insert_with(Vec::new)
                .push(model.id.as_str());
        }
        for ((provider, url, source), ids) in groups {
            let source = match source.as_str() {
                "missing" => "**missing**".to_string(),
                source => code(source),
            };
            let ids: Vec<String> = ids.into_iter().map(code).collect();
            text.push_str(&format!(
                "\n\n**{}**  {}  {source}{BREAK}*{}*",
                code(provider),
                code(url),
                ids.join(", ")
            ));
        }
        text
    }
}

/// Rewrite the `model` and `effort` lines in place. A file that isn't valid TOML is left alone, as is one whose
/// `model` or `effort` isn't a string: replacing it could lose what the user wrote. The new text goes to a
/// temporary file next to the real one (through a symlink, to its target), with the same permissions, then
/// replaces it, so a crash can't leave half a file
fn save_to(path: &Path, model: &str, effort: Option<&str>) -> Result<()> {
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => bail!("cannot read {} ({e})", path.display()),
    };
    // Like parse: say where, but never quote the file, which can hold a key
    let Ok(mut doc) = text.parse::<DocumentMut>() else {
        bail!("{} isn't valid TOML, left unchanged", path.display());
    };
    for key in ["model", "effort"] {
        ensure!(
            doc.get(key).is_none_or(|item| item.as_str().is_some()),
            "`{key}` in {} isn't a string, left unchanged",
            path.display()
        );
    }
    // The file had only tables: the new lines go above the first one. Put a blank line between, so a comment
    // over that table (where toml_edit keeps it) still reads as the table's, not the new lines'
    let had_values = doc.iter().any(|(_, item)| item.is_value());
    doc["model"] = toml_edit::value(model);
    match effort {
        Some(level) => doc["effort"] = toml_edit::value(level),
        None => {
            doc.remove("effort");
        }
    }
    if !had_values && let Some(decor) = doc.iter_mut().find_map(|(_, item)| first_header(item)) {
        let prefix = decor
            .prefix()
            .and_then(|raw| raw.as_str())
            .unwrap_or("")
            .to_owned();
        if !prefix.starts_with('\n') {
            decor.set_prefix(format!("\n{prefix}"));
        }
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let temp = path.with_extension("toml.tmp");
    fs::write(&temp, doc.to_string())?;
    if let Ok(meta) = fs::metadata(&path) {
        fs::set_permissions(&temp, meta.permissions())?;
    }
    fs::rename(&temp, &path).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })?;
    Ok(())
}

/// Where the first `[header]` under item keeps its comments. "[providers.deepseek]" has no "[providers]" line:
/// that table is implicit, and the header (with the comment over it) is its first subtable's
fn first_header(item: &mut toml_edit::Item) -> Option<&mut toml_edit::Decor> {
    match item {
        toml_edit::Item::Table(table) => {
            if table.is_implicit() {
                table.iter_mut().find_map(|(_, item)| first_header(item))
            } else {
                Some(table.decor_mut())
            }
        }
        toml_edit::Item::ArrayOfTables(tables) => tables.get_mut(0).map(|t| t.decor_mut()),
        _ => None,
    }
}

/// Report the problem and line number because the raw TOML diagnostic can quote an API key.
fn parse(text: &str) -> Result<Config> {
    toml::from_str(text).map_err(|error: toml::de::Error| {
        let line = error.span().map_or(1, |s| {
            text.as_bytes()[..s.start]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1
        });
        let problem = match error.message() {
            msg if msg.starts_with("unknown field") => "unknown field",
            msg if msg.starts_with("missing field") => "missing required field",
            msg if msg.starts_with("invalid type") => "wrong field type",
            msg if msg.starts_with("unknown variant") => {
                "expected api = \"openai\" or \"anthropic\""
            }
            _ => "invalid TOML or field value",
        };
        anyhow::anyhow!("{problem} at line {line}")
    })
}

fn deepseek(models: &mut [Model]) -> &mut Model {
    models
        .iter_mut()
        .find(|m| m.provider == "deepseek")
        .expect("built-in DeepSeek model")
}

impl Config {
    /// Apply shared settings first so individual entries can override the URL and variable.
    fn apply_provider(providers: &BTreeMap<String, Provider>, model: &mut Model) {
        if let Some(provider) = providers.get(&model.provider) {
            model.api_key = provider.api_key.clone();
            model.api_key_env = provider.api_key_env.clone();
            if let Some(url) = &provider.base_url {
                model.base_url = url.clone();
            }
        }
    }

    /// Merge entries before checking the startup name so a custom model can be the default.
    fn build(self) -> Result<BuiltConfig> {
        ensure!(
            (10..=95).contains(&self.compaction.at),
            "[compaction] at is a percentage from 10 to 95"
        );
        let mut models = model::builtins();
        for model in &mut models {
            Self::apply_provider(&self.providers, model);
        }
        // A [[models]] override is for chat only. Never redirect the shared web
        // credential to an individual model's endpoint.
        let provider = deepseek(&mut models);
        validate(provider)?;
        let web = WebApi::resolve(provider);
        for entry in self.models {
            ensure!(
                !entry.provider.is_empty()
                    && !entry.provider.contains('/')
                    && !entry.id.is_empty()
                    && !entry
                        .provider
                        .chars()
                        .chain(entry.id.chars())
                        .any(|c| c.is_whitespace() || c.is_control()),
                "invalid model provider or id"
            );
            let mut model = Model::new(&entry.provider, &entry.id, entry.api);
            if let Some(level) = entry.effort {
                ensure!(
                    model.api == Api::AnthropicMessages,
                    "omit effort from custom models with api = \"openai\""
                );
                model.efforts = model::CLAUDE_EFFORTS;
                model.effort = model.efforts.iter().copied().find(|&value| value == level);
                ensure!(
                    model.effort.is_some(),
                    "expected effort to be one of {}",
                    model.efforts.join(", ")
                );
            }
            model.max_tokens = entry.max_tokens;
            ensure!(
                entry.context_window.is_none_or(|window| window >= 1_000),
                "context_window is in tokens and must be at least 1000"
            );
            model.context_window = entry.context_window;
            model.vision = entry.vision.unwrap_or_default();
            model.price = entry.price.unwrap_or_default();
            Self::apply_provider(&self.providers, &mut model);
            if entry.api_key_env.is_some() {
                model.api_key_env = entry.api_key_env;
            }
            if let Some(url) = entry.base_url {
                model.base_url = url;
            }
            if let Some(i) = models
                .iter()
                .position(|m| m.provider == model.provider && m.id == model.id)
            {
                models[i] = model;
            } else {
                models.push(model);
            }
        }
        for model in &mut models {
            validate(model)?;
        }
        Ok(BuiltConfig {
            models,
            web,
            startup: self.model,
            effort: self.effort,
            external_skills: self.skills.external,
            threads: self.threads,
            daemon: self.daemon,
            compaction: self.compaction,
        })
    }
}

/// Check the final settings after inheritance. A key source must exist, but the key
/// itself can wait until the user sends a request.
fn validate(model: &mut Model) -> Result<()> {
    model
        .base_url
        .truncate(model.base_url.trim_end_matches('/').len());
    // Reject credentials in URLs so /config can display the endpoint safely.
    if !reqwest::Url::parse(&model.base_url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    }) {
        bail!(
            "{} needs a valid HTTP(S) base_url without credentials, query or fragment",
            model.name()
        );
    }
    ensure!(
        model.max_tokens != Some(0),
        "{} needs positive max_tokens",
        model.name()
    );
    for rate in [
        model.price.input,
        model.price.output,
        model.price.cache_read,
        model.price.cache_write,
    ]
    .into_iter()
    .flatten()
    {
        ensure!(
            rate.is_finite() && rate >= 0.0,
            "{} needs non-negative finite prices",
            model.name()
        );
    }
    ensure!(
        model
            .api_key
            .as_ref()
            .is_none_or(|key| !key.trim().is_empty()),
        "empty api_key for {}",
        model.provider
    );
    if let Some(name) = &model.api_key_env {
        ensure!(
            !name.is_empty()
                && !name.contains(['=', '\0'])
                && !name.chars().any(char::is_whitespace),
            "invalid api_key_env for {}",
            model.provider
        );
    }
    ensure!(
        model.api_key.is_some() || model.env_names().next().is_some(),
        "{} needs api_key_env or a provider api_key",
        model.name()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_keeps_defaults_without_creating_anything() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".capy/config.toml");
        let registry = Registry::load(Some(&path));
        assert!(!path.parent().unwrap().exists());
        assert!(registry.warning.is_none());
        assert!(registry.describe().contains("missing, not loaded"));
        assert_eq!(registry.startup().name(), DEFAULT_MODEL);
        assert!(registry.find("deepseek-flash").is_none());
        assert!(registry.find("openai/deepseek-flash").is_none());
    }

    #[test]
    fn only_anthropic_entries_can_opt_into_supported_efforts() {
        let build = |api: &str, extra: &str| {
            parse(&format!(
                "[[models]]\nprovider='anthropic'\nid='custom'\napi='{api}'\n{extra}"
            ))
            .unwrap()
            .build()
            .map(|mut config| config.models.pop().unwrap())
        };
        assert!(build("anthropic", "").unwrap().efforts.is_empty());
        assert!(build("openai", "effort='high'").is_err());
        assert!(build("anthropic", "effort='extra'").is_err());
        for level in ["low", "medium", "high", "xhigh", "max"] {
            let custom = build("anthropic", &format!("effort='{level}'")).unwrap();
            assert_eq!(custom.effort, Some(level));
            assert_eq!(custom.efforts, model::CLAUDE_EFFORTS);
        }
    }

    #[test]
    fn documented_example_loads() {
        let example = include_str!("../../CONFIG.md")
            .split_once("```toml\n")
            .unwrap()
            .1
            .split_once("```")
            .unwrap()
            .0;
        let BuiltConfig {
            models, startup, ..
        } = parse(example).unwrap().build().unwrap();
        assert_eq!(startup.as_deref(), Some("anthropic/claude-opus-5-5"));
        let custom = models
            .iter()
            .find(|m| m.name() == "openrouter/some/model")
            .unwrap();
        assert_eq!(custom.api_key_env.as_deref(), Some("OPENROUTER_API_KEY"));
    }

    #[test]
    fn mcp_servers_are_left_to_the_mcp_module() {
        // Even a broken server entry: crate::mcp warns about it, the models still load
        let text = "model = \"anthropic/claude-opus-5-5\"\n[mcp_servers.x]\ncomand = 1\n";
        let built = parse(text).unwrap().build().unwrap();
        assert_eq!(built.startup.as_deref(), Some("anthropic/claude-opus-5-5"));
    }

    #[test]
    fn custom_models_and_provider_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
            model = "router/team/model"
            [providers.anthropic]
            base_url = "https://proxy.example/"
            api_key_env = "MY_KEY"
            [providers.router]
            base_url = "https://router.example/api/v1/"
            api_key_env = "ROUTER_KEY"
            [[models]]
            provider = "router"
            id = "team/model"
            api = "openai"
            max_tokens = 32000
            vision = true
            price = { input = 1.0, output = 5.0, cache_read = 0.1, cache_write = 1.25 }
            [[models]]
            provider = "anthropic"
            id = "claude-opus-5-5"
            api = "anthropic"
            base_url = "https://other.example"
            api_key_env = "OPUS_KEY"
        "#,
        )
        .unwrap();
        let registry = Registry::load(Some(&path));
        assert!(registry.warning.is_none());
        assert_eq!(registry.models.len(), 7);
        let custom = registry.startup();
        assert_eq!(custom.id, "team/model");
        assert_eq!(custom.api, Api::OpenAiCompletions);
        assert_eq!(custom.base_url, "https://router.example/api/v1");
        assert_eq!(custom.api_key_env.as_deref(), Some("ROUTER_KEY"));
        assert_eq!(custom.max_tokens, Some(32000));
        assert!(custom.vision);
        assert_eq!(
            custom.price,
            Price {
                input: Some(1.0),
                output: Some(5.0),
                cache_read: Some(0.1),
                cache_write: Some(1.25),
            }
        );
        assert!(custom.compat.reasoning_field.is_none());
        let opus = registry.find("anthropic/claude-opus-5-5").unwrap();
        assert_eq!(opus.price, Price::default());
        assert_eq!(opus.base_url, "https://other.example");
        assert_eq!(opus.api_key_env.as_deref(), Some("OPUS_KEY"));
        assert!(!opus.compat.refusal_fallbacks);
        assert!(!opus.compat.adaptive_thinking);
        let sonnet = registry.find("anthropic/claude-sonnet-5-5").unwrap();
        assert_eq!(sonnet.base_url, "https://proxy.example");
        assert_eq!(
            sonnet.env_names().collect::<Vec<_>>(),
            ["MY_KEY", "ANTHROPIC_API_KEY", "CLAUDE_API_KEY"]
        );
    }

    #[test]
    fn invalid_config_is_rejected_as_a_whole_without_quoting_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let model = "[[models]]\nprovider='extra'\nid='extra'\napi='openai'\n";
        for bad in [
            "[providers.deepseek]\napi_key='SECRET".to_string(),
            "model=123".into(),
            "unexpected='SECRET'".into(),
            format!("{model}api_key_env='MY_KEY'"),
            format!("{model}base_url='https://example.org'"),
            format!("{model}base_url='https://user:SECRET@example.org'\napi_key_env='MY_KEY'"),
            format!("{model}vision='SECRET'"),
            format!("{model}max_tokens=-1"),
            format!(
                "{model}base_url='https://example.org'\napi_key_env='MY_KEY'\nprice={{ input = -1.0 }}"
            ),
            format!(
                "{model}base_url='https://example.org'\napi_key_env='MY_KEY'\nprice={{ unknown = 1.0 }}"
            ),
        ] {
            fs::write(&path, bad).unwrap();
            let registry = Registry::load(Some(&path));
            assert_eq!(registry.startup().name(), DEFAULT_MODEL);
            assert_eq!(registry.models.len(), 6);
            assert!(registry.describe().contains("exists, not loaded"));
            let warning = registry.warning.unwrap();
            assert!(warning.contains("config.toml"));
            assert!(!warning.contains("SECRET"));
        }
    }

    #[test]
    fn web_uses_provider_even_when_a_builtin_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            r#"
            model = "anthropic/claude-opus-5-5"
            [providers.deepseek]
            base_url = "https://proxy.example/prefix/"
            api_key = "SECRET"
            [[models]]
            provider = "deepseek"
            id = "deepseek-flash"
            api = "openai"
            base_url = "https://chat.example"
        "#,
        )
        .unwrap();
        let mut registry = Registry::load(Some(&path));
        let text = registry.describe();
        assert!(text.contains(
            "*Web tools*      on (DeepSeek, `config file`, `https://proxy.example/prefix`)"
        ));
        assert!(!text.contains("SECRET"));
        let request = registry
            .web
            .as_ref()
            .unwrap()
            .request(&reqwest::Client::new(), "search")
            .build()
            .unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://proxy.example/prefix/v1/tools/search"
        );
        registry.web = None;
        assert!(
            registry
                .describe()
                .contains("*Web tools*      off (missing DeepSeek key)")
        );
    }

    #[test]
    fn unknown_startup_model_warns_without_showing_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "model='missing/model'\n[providers.deepseek]\napi_key='SECRET'",
        )
        .unwrap();
        let registry = Registry::load(Some(&path));
        assert_eq!(registry.startup().name(), DEFAULT_MODEL);
        let text = registry.describe();
        assert!(text.contains("exists, loaded"));
        assert!(text.contains("config file"));
        assert!(!text.contains("SECRET"));
        let warning = registry.warning.unwrap();
        assert_eq!(warning.matches('⚠').count(), 1);
        assert!(warning.contains("unknown model"));
        assert!(!warning.contains("SECRET"));
    }

    #[test]
    fn saving_creates_the_file_and_keeps_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".capy/config.toml");
        let registry = Registry::load(Some(&path));
        let opus = registry.find("anthropic/claude-opus-5-5").unwrap();
        registry.save_choice(opus, Some("max")).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "model = \"anthropic/claude-opus-5-5\"\neffort = \"max\"\n"
        );
        // The model's own default isn't written, and an old effort line goes
        registry.save_choice(opus, opus.effort).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "model = \"anthropic/claude-opus-5-5\"\n"
        );

        let text = "# keep me\nmodel = 'deepseek/deepseek-flash' # old\n\n[providers.deepseek]\napi_key = 'SECRET'\n";
        fs::write(&path, text).unwrap();
        registry.save_choice(opus, Some("low")).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            saved.starts_with("# keep me\nmodel = \"anthropic/claude-opus-5-5\""),
            "{saved}"
        );
        assert!(
            saved.contains("[providers.deepseek]\napi_key = 'SECRET'"),
            "{saved}"
        );
        // effort is a top-level key: before the first table, so it doesn't land inside [providers.deepseek]
        let reloaded = Registry::load(Some(&path));
        assert!(reloaded.warning.is_none(), "{:?}", reloaded.warning);
        assert_eq!(reloaded.startup().name(), "anthropic/claude-opus-5-5");
        assert_eq!(reloaded.startup_effort(), Some("low"));
        assert!(
            reloaded
                .describe()
                .contains("*Startup model*  `anthropic/claude-opus-5-5` · low")
        );
        assert!(!dir.path().join(".capy/config.toml.tmp").exists());
    }

    /// The same steps REGISTRY takes, with the two variables passed in
    #[test]
    fn capy_home_decides_where_the_config_is_loaded_from_and_saved_to() {
        let dir = tempfile::tempdir().unwrap();
        let (home, capy) = (dir.path().join("home"), dir.path().join("capy"));
        fs::create_dir_all(home.join(".capy")).unwrap();
        fs::create_dir_all(&capy).unwrap();
        let in_home = "model = \"anthropic/claude-haiku-5-5\"\n";
        let in_capy = "model = \"anthropic/claude-sonnet-5-5\"\n";
        fs::write(home.join(".capy/config.toml"), in_home).unwrap();
        fs::write(capy.join("config.toml"), in_capy).unwrap();
        let load = |capy_home: Option<&Path>| {
            let home = Home::resolve(capy_home.map(Into::into), Some(home.clone().into())).unwrap();
            Registry::load(Some(&home.config_file()))
        };
        let read = |path: PathBuf| fs::read_to_string(path).unwrap();

        // Set: only that directory's file is read and written
        let registry = load(Some(&capy));
        assert_eq!(registry.startup().name(), "anthropic/claude-sonnet-5-5");
        let opus = registry.find("anthropic/claude-opus-5-5").unwrap();
        registry.save_choice(opus, opus.effort).unwrap();
        let saved = "model = \"anthropic/claude-opus-5-5\"\n";
        assert_eq!(read(capy.join("config.toml")), saved);
        assert_eq!(read(home.join(".capy/config.toml")), in_home);

        // Unset or empty: $HOME/.capy, and the other file stays as it is
        fs::write(capy.join("config.toml"), in_capy).unwrap();
        for unset in [None, Some(Path::new(""))] {
            fs::write(home.join(".capy/config.toml"), in_home).unwrap();
            let registry = load(unset);
            assert_eq!(registry.startup().name(), "anthropic/claude-haiku-5-5");
            let opus = registry.find("anthropic/claude-opus-5-5").unwrap();
            registry.save_choice(opus, opus.effort).unwrap();
            assert_eq!(read(home.join(".capy/config.toml")), saved);
            assert_eq!(read(capy.join("config.toml")), in_capy);
        }
    }

    #[test]
    fn saving_into_a_file_of_tables_keeps_their_comments_apart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let registry = Registry::load(Some(&path));
        let opus = registry.find("anthropic/claude-opus-5-5").unwrap();
        for (text, tail) in [
            (
                "# mine\n[providers.deepseek]\napi_key_env = 'DS'\n",
                "\n# mine\n[providers.deepseek]",
            ),
            (
                "[[models]]\nprovider = 'x'\nid = 'y'\napi = 'openai'\n",
                "\n[[models]]",
            ),
        ] {
            fs::write(&path, text).unwrap();
            registry.save_choice(opus, None).unwrap();
            let saved = fs::read_to_string(&path).unwrap();
            assert!(
                saved.starts_with(&format!("model = \"anthropic/claude-opus-5-5\"\n{tail}")),
                "{saved}"
            );
            // Saving again doesn't add more blank lines
            registry.save_choice(opus, None).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), saved);
        }
    }

    #[test]
    fn saving_leaves_a_file_it_cant_edit_safely_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let registry = Registry::load(Some(&path));
        let opus = registry.find("anthropic/claude-opus-5-5").unwrap();
        for text in [
            "model = [oops\napi_key = 'SECRET'",
            "[model]\nid = 'x'\n",
            "effort = { a = 1 }\n",
        ] {
            fs::write(&path, text).unwrap();
            let error = registry
                .save_choice(opus, Some("max"))
                .unwrap_err()
                .to_string();
            assert!(error.contains("left unchanged"), "{error}");
            assert!(!error.contains("SECRET"), "{error}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        // No file path (no capy home, or tests): nothing to do
        assert!(Registry::load(None).save_choice(opus, None).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn saving_keeps_permissions_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles.toml");
        fs::write(&real, "[providers.deepseek]\napi_key = 'SECRET'\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let registry = Registry::load(Some(&link));
        let opus = registry.find("anthropic/claude-opus-5-5").unwrap();
        registry.save_choice(opus, None).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::read_to_string(&real)
                .unwrap()
                .contains("model = \"anthropic/claude-opus-5-5\"")
        );
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn an_effort_the_startup_model_lacks_warns_and_uses_its_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "model = 'deepseek/deepseek-flash'\neffort = 'xhigh'\n",
        )
        .unwrap();
        let registry = Registry::load(Some(&path));
        assert_eq!(registry.startup().name(), "deepseek/deepseek-flash");
        assert_eq!(registry.startup_effort(), None);
        assert!(registry.warning.unwrap().contains("has no effort `xhigh`"));
    }

    #[test]
    fn skills_external_config_defaults_opt_out_validation_and_save_preservation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        // Missing file defaults to true.
        assert!(Registry::load(Some(&path)).external_skills());

        // Explicit [skills] external = false disables external skill folders.
        fs::write(&path, "[skills]\nexternal = false\n").unwrap();
        let registry = Registry::load(Some(&path));
        assert!(registry.warning.is_none(), "{:?}", registry.warning);
        assert!(!registry.external_skills());
        assert!(registry.describe().contains("*External skills*  off"));

        // Saving model choice keeps [skills] intact.
        let opus = registry.find("anthropic/claude-opus-5-5").unwrap();
        registry.save_choice(opus, None).unwrap();
        let reloaded = Registry::load(Some(&path));
        assert!(reloaded.warning.is_none(), "{:?}", reloaded.warning);
        assert!(!reloaded.external_skills());
        assert_eq!(reloaded.startup().name(), "anthropic/claude-opus-5-5");

        // Empty [skills] table keeps the default true.
        fs::write(&path, "[skills]\n").unwrap();
        let registry = Registry::load(Some(&path));
        assert!(registry.warning.is_none(), "{:?}", registry.warning);
        assert!(registry.external_skills());

        // Unknown field or wrong type in [skills] rejects the config with a warning and restores defaults.
        for bad in [
            "[skills]\nexternal = false\nextra = true\n",
            "[skills]\nexternal = 'no'\n",
        ] {
            fs::write(&path, bad).unwrap();
            let registry = Registry::load(Some(&path));
            assert!(registry.external_skills());
            assert!(registry.describe().contains("exists, not loaded"));
            assert!(registry.warning.is_some());
        }
    }

    #[test]
    fn background_processes_are_on_unless_the_file_says_no() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(Registry::load(None).daemon().enabled);
        for (text, enabled) in [
            ("", true),
            ("[daemon]\n", true),
            ("[daemon]\nenabled = false\n", false),
        ] {
            fs::write(&path, text).unwrap();
            let registry = Registry::load(Some(&path));
            assert!(registry.warning.is_none(), "{:?}", registry.warning);
            assert_eq!(registry.daemon().enabled, enabled, "{text}");
            let described = registry.describe().contains("*Background processes*  off");
            assert_eq!(described, !enabled);
        }
        fs::write(&path, "[daemon]\nenabled = 'no'\n").unwrap();
        let registry = Registry::load(Some(&path));
        assert!(registry.daemon().enabled && registry.warning.is_some());
    }

    #[test]
    fn compaction_is_automatic_at_80_percent_unless_the_file_says_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let default = CompactionConfig { auto: true, at: 80 };
        let custom = "model = \"x/y\"\n[[models]]\nprovider = \"x\"\nid = \"y\"\napi = \"openai\"\n\
                      base_url = \"https://x.example\"\napi_key_env = \"X_KEY\"\n";
        for (text, expected, described) in [
            (
                "",
                default,
                "at 80% of the context window (1,000,000 tokens)",
            ),
            (
                "[compaction]\nat = 60\n",
                CompactionConfig { at: 60, ..default },
                "at 60% of the context window (1,000,000 tokens)",
            ),
            (
                "[compaction]\nauto = false\n",
                CompactionConfig {
                    auto: false,
                    ..default
                },
                "only `/compact` (`[compaction] auto = false`)",
            ),
            (
                custom,
                default,
                "unknown for the startup model: set `context_window`",
            ),
            (
                &format!("{custom}context_window = 32000\n"),
                default,
                "at 80% of the context window (32,000 tokens)",
            ),
        ] {
            fs::write(&path, text).unwrap();
            let registry = Registry::load(Some(&path));
            assert_eq!(registry.warning, None);
            assert_eq!(registry.compaction(), expected, "{text}");
            let config = registry.describe();
            assert!(config.contains(described), "{config}");
        }
        for bad in [
            "[compaction]\nat = 9\n",
            "[compaction]\nat = 96\n",
            "[compaction]\nat = '80%'\n",
            "[compaction]\non = true\n",
            &format!("{custom}context_window = 0\n"),
        ] {
            fs::write(&path, bad).unwrap();
            let registry = Registry::load(Some(&path));
            assert!(registry.warning.is_some(), "{bad}");
            assert_eq!(registry.compaction(), default);
        }
    }

    #[test]
    fn threads_config_defaults_values_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let defaults = ThreadsConfig {
            keep_days: 90,
            persist: true,
        };
        assert_eq!(Registry::load(Some(&path)).threads(), defaults);
        assert_eq!(Registry::load(None).threads(), defaults);

        fs::write(&path, "[threads]\n").unwrap();
        let registry = Registry::load(Some(&path));
        assert!(registry.warning.is_none(), "{:?}", registry.warning);
        assert_eq!(registry.threads(), defaults);
        assert!(registry.describe().contains("*Threads kept*   90 days"));

        fs::write(&path, "[threads]\nkeep_days = 0\npersist = false\n").unwrap();
        let registry = Registry::load(Some(&path));
        assert!(registry.warning.is_none(), "{:?}", registry.warning);
        assert_eq!(
            registry.threads(),
            ThreadsConfig {
                keep_days: 0,
                persist: false
            }
        );
        assert!(registry.describe().contains("*Threads kept*   not saved"));

        fs::write(&path, "[threads]\nkeep_days = 7\n").unwrap();
        let registry = Registry::load(Some(&path));
        assert_eq!(registry.threads().keep_days, 7);
        assert!(registry.threads().persist);

        // Saving a model choice keeps the table
        let opus = registry.find("anthropic/claude-opus-5-5").unwrap();
        registry.save_choice(opus, None).unwrap();
        assert_eq!(Registry::load(Some(&path)).threads().keep_days, 7);

        // A bad value or an unknown key rejects the file, like the other tables
        for bad in [
            "[threads]\nkeep_days = -1\n",
            "[threads]\nkeep_days = 'forever'\n",
            "[threads]\npersist = 'no'\n",
            "[threads]\nkeep = 3\n",
        ] {
            fs::write(&path, bad).unwrap();
            let registry = Registry::load(Some(&path));
            assert_eq!(registry.threads(), defaults, "{bad}");
            assert!(registry.warning.is_some(), "{bad}");
        }
    }
}
