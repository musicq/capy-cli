//! The model table tells the adapters which protocol to use, where to send requests
//! and how to find the key. Models that speak the same protocol can differ in the
//! extra fields they accept, so those choices live here too.
//!
//! The session registry owns the strings for both built-ins and user-defined models
//! so background tasks can borrow either for as long as a request takes.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// One adapter per protocol so compatible providers can share the same request and stream handling.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub enum Api {
    /// OpenAI Chat Completions and compatible APIs such as DeepSeek.
    #[serde(rename = "openai")]
    OpenAiCompletions,
    /// Anthropic Messages, where Claude returns a series of typed content blocks.
    #[serde(rename = "anthropic")]
    AnthropicMessages,
    /// The test provider (scripted.rs): replays CAPY_TEST_LLM_SCRIPT instead of calling a server.
    /// Never accepted from the config file.
    #[serde(skip)]
    Scripted,
}

/// Keep vendor differences out of the adapters. A compatible endpoint may reject
/// extra fields, so custom models start with all extensions off.
#[derive(Debug, Clone, Default)]
pub struct Compat {
    /// Where to read and replay assistant thinking. DeepSeek expects it back in reasoning_content.
    pub reasoning_field: Option<&'static str>,
    /// Ask Claude to choose how much to think and return summaries with signed thinking blocks.
    pub adaptive_thinking: bool,
    /// Let Anthropic cache the repeated prefix since every turn sends the whole conversation.
    pub prompt_caching: bool,
    /// Let the server retry a refusal on its recommended model. Only send the beta header when enabled.
    pub refusal_fallbacks: bool,
}

pub(super) const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// Optional list prices in USD per million tokens. Any omitted component has an unknown cost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    /// Base input tokens (cache misses on DeepSeek)
    pub input: Option<f64>,
    pub output: Option<f64>,
    /// Prompt tokens read from the cache (cache hits)
    pub cache_read: Option<f64>,
    /// Prompt tokens written to the cache (5-minute TTL on Anthropic)
    pub cache_write: Option<f64>,
}

/// Everything an adapter needs after applying the config. Avoid Debug because a model can hold a key.
#[derive(Clone)]
pub struct Model {
    /// Groups models that share settings and distinguishes the same id on different services.
    pub provider: String,
    /// The name the API expects, without capy's provider prefix. It may contain more slashes.
    pub id: String,
    /// Select the adapter independently of the provider so custom services can reuse it.
    pub api: Api,
    /// The endpoint before the adapter appends its protocol's request path.
    pub base_url: String,
    /// The provider's inline key takes precedence over every environment variable.
    pub(super) api_key: Option<String>,
    /// Without an inline key, try this variable first, then the provider's built-in variables.
    /// Anthropic Messages can still try `ant auth login` credentials if none have a key.
    pub(super) api_key_env: Option<String>,
    /// Output limit per request. Leave it out for the server default unless the API requires a limit.
    pub max_tokens: Option<u32>,
    /// How much the model can take, prompt and reply together, in tokens. None: nobody said
    pub context_window: Option<u64>,
    /// Default thinking effort. None leaves the choice to the server and avoids unsupported parameters.
    pub effort: Option<&'static str>,
    /// In cycling order. Empty for models without an effort control.
    pub efforts: &'static [&'static str],
    /// Stop images in the UI when the model can't see them, before the API rejects the request.
    pub vision: bool,
    /// Optional list prices (USD per million tokens) for the UI's cost estimate.
    pub price: Price,
    /// Only enable the protocol extensions this particular model understands.
    pub compat: Compat,
}

/// Start with the first of these that has a key when the config omits the model or names one we can't find.
pub const DEFAULT_MODELS: [&str; 2] = [DEFAULT_MODEL, "anthropic/claude-opus-5-6"];
/// The one when none has
pub const DEFAULT_MODEL: &str = "deepseek/deepseek-flash";

impl Model {
    /// Start with the known provider URL and no optional features. A new provider
    /// must supply its own URL before the registry can accept the model.
    pub(crate) fn new(provider: &str, id: &str, api: Api) -> Self {
        Self {
            provider: provider.into(),
            id: id.into(),
            api,
            base_url: match provider {
                "deepseek" => "https://api.deepseek.com",
                "anthropic" => "https://api.anthropic.com",
                _ => "",
            }
            .into(),
            api_key: None,
            api_key_env: None,
            max_tokens: None,
            context_window: None,
            effort: None,
            efforts: &[],
            vision: false,
            price: Price::default(),
            compat: Compat::default(),
        }
    }

    /// The model's own copy of an effort level, or an error that says which it has
    pub fn offers(&self, level: &str) -> Result<&'static str, String> {
        let offered = self
            .efforts
            .iter()
            .copied()
            .find(|&offered| offered == level);
        offered.ok_or_else(|| match self.efforts {
            [] => format!("{} has no effort levels", self.name()),
            efforts => format!(
                "{} has no effort `{level}`; it offers {}",
                self.name(),
                efforts.join(", ")
            ),
        })
    }

    /// What a request asks for: never more than the model allows
    pub(super) fn output_limit(&self, wanted: Option<u32>) -> Option<u32> {
        match (self.max_tokens, wanted) {
            (Some(limit), Some(wanted)) => Some(limit.min(wanted)),
            (limit, wanted) => wanted.or(limit),
        }
    }

    /// Use a session override only when this model accepts it.
    pub(super) fn request_effort(&self, selected: Option<&'static str>) -> Option<&'static str> {
        selected
            .filter(|level| self.efforts.contains(level))
            .or(self.effort)
    }

    /// Use the same unambiguous name in the config and in `/model`, e.g. deepseek/deepseek-flash.
    pub fn name(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }

    /// Share the lookup order with the missing-key error. A configured variable can
    /// move a built-in name to the front without listing it twice.
    pub(super) fn env_names(&self) -> impl Iterator<Item = &str> {
        let defaults: &[&str] = match self.provider.as_str() {
            "deepseek" => &["DEEPSEEK_API_KEY"],
            "anthropic" => &["ANTHROPIC_API_KEY", "CLAUDE_API_KEY"],
            _ => &[],
        };
        let configured = self.api_key_env.as_deref();
        configured.into_iter().chain(
            defaults
                .iter()
                .copied()
                .filter(move |name| Some(*name) != configured),
        )
    }

    /// Only the Anthropic provider can use the signed-in account. Other services
    /// that speak Messages shouldn't receive the user's ant login token.
    /// Whether ant is signed in takes too long to ask here.
    pub fn can_use_ant(&self) -> bool {
        self.provider == "anthropic" && self.api == Api::AnthropicMessages && ant_installed()
    }
}

/// Whether there is an `ant` to run. In tests always, whatever the developer has
fn ant_installed() -> bool {
    cfg!(test) || ant().is_some()
}

/// Anthropic's `ant` in the user's PATH
pub(super) fn ant() -> Option<PathBuf> {
    find_ant(&std::env::var_os("PATH")?)
}

fn find_ant(path: &OsStr) -> Option<PathBuf> {
    let mut files = std::env::split_paths(path).map(|dir| dir.join("ant"));
    files.find(|file| is_program(file) && !is_apaches(file))
}

fn is_program(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let meta = file.metadata();
    meta.is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Apache's build tool for Java has the same name, and many Linux machines have it. It is a script, with its licence at
/// the top, or a short one of Homebrew's that finds Java for it
fn is_apaches(ant: &Path) -> bool {
    use std::io::Read as _;
    let mut start = Vec::new();
    let read = std::fs::File::open(ant).and_then(|file| file.take(4096).read_to_end(&mut start));
    let start = String::from_utf8_lossy(&start);
    let marks = ["Apache Software Foundation", "JAVA_HOME"];
    read.is_ok() && start.starts_with("#!") && marks.iter().any(|mark| start.contains(mark))
}

/// Give each registry a fresh table so config overrides leave the defaults intact.
pub(super) fn builtins() -> Vec<Model> {
    // Both models allow 384K tokens per reply, well above the default in thinking mode.
    // Use reasoning_effort alone: "none" disables thinking, "high" is the default.
    // https://api-docs.deepseek.com/api/create-chat-completion/
    // https://api-docs.deepseek.com/guides/thinking_mode
    // List prices (USD per 1M tokens) use peak rates; off-peak (outside 01:00–04:00 &
    // 06:00–10:00 UTC Mon–Fri, plus weekends and Chinese public holidays) is 50% of peak.
    // DeepSeek caches automatically on disk with no separate cache-write charge.
    // https://api-docs.deepseek.com/quick_start/pricing/
    let deepseek = |id, vision, input, output, cache_read| Model {
        max_tokens: Some(393_216),
        // The page says "1M"
        context_window: Some(1_000_000),
        effort: Some("high"),
        efforts: &["none", "low", "high", "max"],
        vision,
        price: Price {
            input: Some(input),
            output: Some(output),
            cache_read: Some(cache_read),
            cache_write: None,
        },
        compat: Compat {
            reasoning_field: Some("reasoning_content"),
            ..Compat::default()
        },
        ..Model::new("deepseek", id, Api::OpenAiCompletions)
    };

    // All six: vision, 1M context, 128K standard output, adaptive thinking and five effort levels.
    // https://platform.claude.com/docs/en/models/overview
    // https://platform.claude.com/docs/en/build-with-claude/thinking/adaptive
    // https://platform.claude.com/docs/en/build-with-claude/extended-thinking
    // https://platform.claude.com/docs/en/build-with-claude/effort
    // Haiku only supports client-side retry. Don't send fallbacks or the beta header.
    // https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback/server-side-fallback
    // List prices (USD per 1M tokens) include cache hits/refreshes and 5-minute cache writes
    // (matching the ephemeral cache_control that anthropic.rs sends).
    // https://platform.claude.com/docs/en/about-claude/pricing
    let claude = |id, effort, refusal_fallbacks, input, output, cache_read, cache_write| Model {
        max_tokens: Some(128_000),
        context_window: Some(1_000_000),
        effort: Some(effort),
        efforts: CLAUDE_EFFORTS,
        vision: true,
        price: Price {
            input: Some(input),
            output: Some(output),
            cache_read: Some(cache_read),
            cache_write: Some(cache_write),
        },
        compat: Compat {
            adaptive_thinking: true,
            prompt_caching: true,
            refusal_fallbacks,
            ..Compat::default()
        },
        ..Model::new("anthropic", id, Api::AnthropicMessages)
    };
    vec![
        // Flash accepts the image_url blocks with base64 data URLs that openai.rs builds.
        // https://api-docs.deepseek.com/guides/vision
        // Peak: $0.30 input (miss), $1.20 output, $0.006 cache hit (off-peak is half).
        deepseek("deepseek-flash", true, 0.30, 1.20, 0.006),
        // Only Flash has documented image support, so treat Pro as text-only for now.
        // Peak: $1.32 input (miss), $3.96 output, $0.044 cache hit (off-peak is half).
        deepseek("deepseek-v4-pro", false, 1.32, 3.96, 0.044),
        // $8 input, $40 output, $0.20 cache read (0.025x), $10 5m cache write.
        claude("claude-fable-5-2", "high", true, 8.0, 40.0, 0.20, 10.0),
        // The 5.6 models start at medium, which is their default and what Anthropic says to start with.
        // https://platform.claude.com/docs/en/build-with-claude/effort
        // $4 input, $20 output, $0.20 cache read (0.05x), $5 5m cache write.
        claude("claude-opus-5-6", "medium", true, 4.0, 20.0, 0.20, 5.0),
        // Opus defaults to medium. Use high to give it more room to reason about code.
        // $4 input, $20 output, $0.20 cache read (0.05x), $5 5m cache write.
        claude("claude-opus-5-5", "high", true, 4.0, 20.0, 0.20, 5.0),
        // Both Sonnets: $2 input, $10 output, $0.10 cache read (0.05x), $2.50 5m cache write.
        claude("claude-sonnet-5-6", "medium", true, 2.0, 10.0, 0.10, 2.50),
        claude("claude-sonnet-5-5", "high", true, 2.0, 10.0, 0.10, 2.50),
        // Simplification: uses the <=100K prompt tier ($0.10/$0.50/$0.01/$0.125);
        // prompts over 100K tokens are billed at 5x ($0.50/$2.50/$0.05/$0.625).
        claude("claude-haiku-5-5", "medium", false, 0.10, 0.50, 0.01, 0.125),
    ]
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn apaches_ant_is_another_program() {
        let dir = tempfile::tempdir().unwrap();
        let ants = [
            (
                "apache",
                "#! /bin/sh\n\n# Licensed to the Apache Software Foundation (ASF) under one or more\n",
            ),
            (
                "homebrew",
                "#!/bin/bash\nJAVA_HOME=\"${JAVA_HOME:-/opt/openjdk}\" exec \"/opt/ant/bin/ant\" \"$@\"\n",
            ),
            // A program that only has the words somewhere in it, and one that a version manager stands in for
            ("anthropic", "\x7fELF JAVA_HOME Apache Software Foundation"),
            ("shim", "#!/bin/sh\nexec some-manager run ant \"$@\"\n"),
        ];
        let file = |name: &str| dir.path().join(name).join("ant");
        for (name, text) in ants {
            std::fs::create_dir(dir.path().join(name)).unwrap();
            std::fs::write(file(name), text).unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(file(name), mode).unwrap();
        }
        let find = |names: &[&str]| {
            let dirs = names.iter().map(|name| dir.path().join(name));
            find_ant(&std::env::join_paths(dirs).unwrap())
        };
        assert_eq!(find(&["apache", "homebrew", "nowhere"]), None);
        assert_eq!(find(&["apache", "anthropic"]), Some(file("anthropic")));
        assert_eq!(find(&["homebrew", "shim"]), Some(file("shim")));
    }
}
