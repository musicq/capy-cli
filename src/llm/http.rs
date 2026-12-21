//! Small HTTP helpers shared by both adapters.

use anyhow::{Context as _, bail};

use super::model::Model;

/// Resolve the key and its source together so the UI reports the same choice the adapter makes.
struct Key {
    /// Safe to show in `/config`, for example "env CLAUDE_API_KEY".
    source: String,
    /// Keep the secret inside the HTTP layer so it stays out of the conversation.
    value: String,
}

/// Prefer the inline key and skip blank variables so later sources still work.
/// Inject the environment reader so tests can check precedence without changing the process environment.
fn lookup(model: &Model, env: impl Fn(&str) -> Option<String>) -> Option<Key> {
    if let Some(value) = &model.api_key {
        return Some(Key {
            source: "config file".into(),
            value: value.clone(),
        });
    }
    model.env_names().find_map(|name| {
        let value = env(name).filter(|s| !s.trim().is_empty())?;
        Some(Key {
            source: format!("env {name}"),
            value,
        })
    })
}

/// Use the current environment and treat an unreadable variable like an unset one.
fn key(model: &Model) -> Option<Key> {
    lookup(model, |name| std::env::var(name).ok())
}

/// Standalone DeepSeek tools share one provider credential across all chat models.
/// Resolve it once so the prompt, tool list and /config agree throughout the session.
pub struct WebApi {
    pub base_url: String,
    key: Key,
}

impl WebApi {
    pub(super) fn resolve(model: &Model) -> Option<Self> {
        Some(Self {
            base_url: model.base_url.clone(),
            key: key(model)?,
        })
    }

    pub(super) fn source(&self) -> &str {
        &self.key.source
    }

    pub fn request(&self, client: &reqwest::Client, tool: &str) -> reqwest::RequestBuilder {
        let base = self.base_url.strip_suffix("/v1").unwrap_or(&self.base_url);
        client
            .post(format!("{base}/v1/tools/{tool}"))
            .bearer_auth(&self.key.value)
    }
}

impl Model {
    /// Let `/model` and `/config` check for a key without exposing its value or running ant.
    pub fn key_source(&self) -> Option<String> {
        if self.api == super::Api::Scripted {
            return Some("no key needed (scripted)".into());
        }
        key(self).map(|key| key.source)
    }
}

/// Get the key for a request. If none is set, name the sources we tried so the user
/// knows what to fix. The Anthropic adapter can still try the signed-in account.
pub fn api_key(model: &Model) -> anyhow::Result<String> {
    if let Some(key) = key(model) {
        return Ok(key.value);
    }
    let names = model.env_names().collect::<Vec<_>>().join(", ");
    bail!(
        "no API key for {}: checked config file and {names}",
        model.provider
    )
}

/// Send a request. On failure (wrong key, no balance, bad parameters...) the server explains why in the body, so read it and include it in the error
pub async fn send(
    request: reqwest::RequestBuilder,
    model: &Model,
) -> anyhow::Result<reqwest::Response> {
    let response = request.send().await.context("could not send the request")?;
    let status = response.status();
    if !status.is_success() {
        let mut body = response.text().await.unwrap_or_default();
        // A compatible endpoint may echo a rejected credential in its error.
        if let Some(key) = key(model) {
            body = body.replace(&key.value, "[redacted]");
        }
        bail!("{} returned {status}: {body}", model.provider);
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Api;

    #[test]
    fn missing_key_error_names_the_configured_source() {
        let mut model = Model::new("custom", "test", Api::AnthropicMessages);
        model.api_key_env = Some("CAPY_TEST_UNSET_E9366AFD1E41".into());
        let message = api_key(&model).unwrap_err().to_string();
        assert!(
            message.contains("config file") && message.contains("CAPY_TEST_UNSET_E9366AFD1E41")
        );
        assert!(!message.contains("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn key_precedence_and_blank_values() {
        let mut model = Model::new("anthropic", "test", Api::AnthropicMessages);
        let env = |name: &str| Some(format!("secret from {name}"));
        assert_eq!(lookup(&model, env).unwrap().source, "env ANTHROPIC_API_KEY");
        assert_eq!(
            lookup(&model, |name| if name == "CLAUDE_API_KEY" {
                env(name)
            } else {
                Some(" ".into())
            })
            .unwrap()
            .source,
            "env CLAUDE_API_KEY"
        );
        model.api_key_env = Some("CUSTOM".into());
        assert_eq!(lookup(&model, env).unwrap().source, "env CUSTOM");
        assert_eq!(
            lookup(&model, |name| (name == "ANTHROPIC_API_KEY")
                .then(|| "value".into()))
            .unwrap()
            .source,
            "env ANTHROPIC_API_KEY"
        );
        model.api_key_env = Some("CLAUDE_API_KEY".into());
        assert_eq!(
            model.env_names().collect::<Vec<_>>(),
            ["CLAUDE_API_KEY", "ANTHROPIC_API_KEY"]
        );
        model.api_key = Some("inline secret".into());
        assert_eq!(lookup(&model, env).unwrap().source, "config file");
        assert_eq!(api_key(&model).unwrap(), "inline secret");
    }
}
