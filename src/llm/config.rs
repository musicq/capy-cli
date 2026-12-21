//! Read the optional global configuration once. Never write the file, even on error.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Result, bail, ensure};
use serde::Deserialize;

use super::model::{self, Api, DEFAULT_MODEL, Model, Price};

/// Own the entire table for the lifetime of the process. The UI and spawned tasks
/// can borrow &'static Model without leaking each string or locking on lookups.
pub static REGISTRY: LazyLock<Registry> = LazyLock::new(|| {
    let path = if cfg!(test) {
        None
    } else {
        std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| PathBuf::from(home).join(".capy/config.toml"))
    };
    Registry::load(path.as_deref())
});

/// Keep the effective settings and the result of loading them together so `/config`
/// can explain how this session started even if the file has since changed.
pub struct Registry {
    /// Shared by the picker and the adapters so every listed model can be selected.
    pub models: Vec<Model>,
    /// Combine startup problems into one UI message that stays out of the model's history.
    pub warning: Option<String>,
    /// Remember the initial choice separately because `/model` only changes the current session.
    startup: String,
    /// Show where capy looked even when the user hasn't created the file yet.
    path: String,
    /// Distinguish a missing file from one we found but couldn't use.
    status: &'static str,
}

/// Read the whole file before applying any settings so a bad entry can't leave a partial configuration.
#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Config {
    /// The initial provider/id. Omit it to keep capy's default.
    model: Option<String>,
    /// Share a service's credentials and endpoint across all its models.
    providers: BTreeMap<String, Provider>,
    /// Apply additions and replacements in file order so the last definition of a name wins.
    models: Vec<Entry>,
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
    /// Opt into the Messages effort control with this initial level.
    effort: Option<String>,
    /// Require an explicit opt-in before sending images to an unfamiliar model.
    vision: Option<bool>,
    /// Optional list prices in USD per million tokens, for the session cost estimate.
    price: Option<Price>,
}

impl Registry {
    /// Start from working defaults so a missing or invalid file can't prevent startup.
    /// Accept the path here so tests can use a temporary directory or skip file access entirely.
    pub fn load(path: Option<&Path>) -> Self {
        let mut registry = Self {
            models: model::builtins(),
            warning: None,
            startup: DEFAULT_MODEL.into(),
            path: path.map_or_else(|| "~/.capy/config.toml".into(), |p| p.display().to_string()),
            status: "no HOME, not loaded",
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
            Ok((models, startup)) => {
                registry.models = models;
                registry.status = "exists, loaded";
                if let Some(name) = startup {
                    if registry.find(&name).is_some() {
                        registry.startup = name;
                    } else {
                        warnings.push(format!("unknown model `{name}`, using `{DEFAULT_MODEL}`"));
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

    /// Group models that share an endpoint and key source to keep `/config` short.
    /// Show where credentials come from without printing keys or checking the ant session.
    pub fn describe(&self) -> String {
        let mut text = format!(
            "Config file `{}` ({})\n\nStartup model `{}`\n",
            self.path, self.status, self.startup
        );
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
            text.push_str(&format!(
                "\n- `{provider}` — `{url}` — {source} ({})",
                ids.join(", ")
            ));
        }
        text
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
    fn build(self) -> Result<(Vec<Model>, Option<String>)> {
        let mut models = model::builtins();
        for model in &mut models {
            Self::apply_provider(&self.providers, model);
        }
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
        Ok((models, self.model))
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
            .map(|(mut models, _)| models.pop().unwrap())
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
        let (models, startup) = parse(example).unwrap().build().unwrap();
        assert_eq!(startup.as_deref(), Some("anthropic/claude-opus-5-5"));
        let custom = models
            .iter()
            .find(|m| m.name() == "openrouter/some/model")
            .unwrap();
        assert_eq!(custom.api_key_env.as_deref(), Some("OPENROUTER_API_KEY"));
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
}
