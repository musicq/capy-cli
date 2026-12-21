//! The model table: which protocol each model uses, where requests go, which environment variable holds the key.
//!
//! Hard-coded for now: enough, and easiest to follow; a config file can come when users need custom models.
//! Context length, prices and so on get added from the official docs when we first need them

/// Protocol. One adapter per protocol
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Api {
    /// OpenAI Chat Completions and the compatible APIs of other vendors
    OpenAiCompletions,
    /// Anthropic Messages (Claude)
    AnthropicMessages,
}

/// Differences in detail between vendors and models on the same protocol go here,
/// and the adapter adjusts to them, instead of `if provider == "deepseek"` everywhere
#[derive(Debug)]
pub struct Compat {
    /// OpenAI-compatible: which field of the assistant message holds the thinking. DeepSeek uses reasoning_content
    pub reasoning_field: Option<&'static str>,
    /// Anthropic: when a safety policy refuses, let the server switch to another model and carry on (fallbacks: "default")
    pub refusal_fallbacks: bool,
}

#[derive(Debug)]
pub struct Model {
    /// Vendor; together with id it makes "deepseek/deepseek-flash"
    pub provider: &'static str,
    /// Model name sent to the API
    pub id: &'static str,
    pub api: Api,
    pub base_url: &'static str,
    /// Which environment variable holds the API key
    pub api_key_env: &'static str,
    /// Output limit per request. None = not sent, use the server default (Anthropic requires it)
    pub max_tokens: Option<u32>,
    /// Thinking effort. None = not sent, use the server default
    pub effort: Option<&'static str>,
    /// Whether it understands images. If not, images are stopped before sending instead of waiting for a confusing API error
    pub vision: bool,
    pub compat: Compat,
}

// Both models allow 384K tokens per reply, well above the default in thinking mode.
// https://api-docs.deepseek.com/api/create-chat-completion/ (max_tokens)
const DEEPSEEK_MAX_TOKENS: u32 = 393_216;

const DEEPSEEK_COMPAT: Compat = Compat {
    reasoning_field: Some("reasoning_content"),
    refusal_fallbacks: false,
};

/// Static data that lives for the whole program: pass &'static Model everywhere, no clone, no lifetimes to manage
pub static MODELS: &[Model] = &[
    Model {
        provider: "deepseek",
        id: "deepseek-flash",
        api: Api::OpenAiCompletions,
        base_url: "https://api.deepseek.com",
        api_key_env: "DEEPSEEK_API_KEY",
        max_tokens: Some(DEEPSEEK_MAX_TOKENS),
        // DeepSeek thinks by default, at effort high
        effort: None,
        // Flash can see images (api-docs.deepseek.com/guides/vision): an image_url block in the user message,
        // whose url is a data URL like data:image/png;base64,..., exactly what openai.rs builds
        vision: true,
        compat: DEEPSEEK_COMPAT,
    },
    Model {
        provider: "deepseek",
        // The docs only say Flash supports images, so treat Pro as not supporting them for now
        id: "deepseek-v4-pro",
        api: Api::OpenAiCompletions,
        base_url: "https://api.deepseek.com",
        api_key_env: "DEEPSEEK_API_KEY",
        max_tokens: Some(DEEPSEEK_MAX_TOKENS),
        // DeepSeek thinks by default, at effort high
        effort: None,
        vision: false,
        compat: DEEPSEEK_COMPAT,
    },
    Model {
        provider: "anthropic",
        id: "claude-opus-5-5",
        api: Api::AnthropicMessages,
        base_url: "https://api.anthropic.com",
        // If it's not set, the adapter tries the account logged in with `ant auth login`
        api_key_env: "ANTHROPIC_API_KEY",
        max_tokens: Some(64_000),
        // This model defaults to medium; high is safer for writing code
        effort: Some("high"),
        vision: true,
        compat: Compat {
            reasoning_field: None,
            refusal_fallbacks: true,
        },
    },
];

pub const DEFAULT_MODEL: &str = "deepseek/deepseek-flash";

/// Find a model by "vendor/model name"
pub fn find(name: &str) -> Option<&'static Model> {
    let (provider, id) = name.split_once('/')?;
    MODELS
        .iter()
        .find(|model| model.provider == provider && model.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_by_full_name() {
        assert_eq!(find(DEFAULT_MODEL).unwrap().id, "deepseek-flash");
        assert!(find("deepseek-flash").is_none());
        assert!(find("openai/deepseek-flash").is_none());
    }
}
