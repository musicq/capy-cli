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

/// A refusal capy can do something about. Everything else stays a text for the user
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Claude's signed thinking belongs to the system prompt, the tools and the messages before it, and one of them is
    /// different now. The rest of the conversation is fine
    /// https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks
    OldThinking,
    /// The conversation doesn't fit the model's context window
    TooLong,
    /// Too many requests, or an error on the server's side: the same request may work in a moment
    Unavailable,
}

/// An error that is a [`Refusal`], with what the server said
#[derive(Debug)]
pub struct Refused {
    pub why: Refusal,
    message: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

/// Why the request was refused, if it was for one of the known reasons
pub fn refusal(error: &anyhow::Error) -> Option<Refusal> {
    error.downcast_ref::<Refused>().map(|refused| refused.why)
}

/// The same request may work in a moment: the server was busy or had an error, or the connection broke
pub fn may_pass(error: &anyhow::Error) -> bool {
    let network = |e: &reqwest::Error| {
        e.is_connect() || e.is_timeout() || e.is_request() || e.is_body() || e.is_decode()
    };
    refusal(error) == Some(Refusal::Unavailable)
        || error
            .chain()
            .any(|e| e.downcast_ref::<reqwest::Error>().is_some_and(network))
}

/// An error the server reports in the middle of a reply that began well
pub(super) fn unavailable(message: String) -> anyhow::Error {
    let why = Refusal::Unavailable;
    Refused { why, message }.into()
}

/// An error in a few words, for a line that only names the reason. The log has all of it
pub fn short_reason(error: &anyhow::Error) -> String {
    let network = |e: &reqwest::Error| match () {
        () if e.is_timeout() => Some("the network request timed out"),
        () if e.is_connect() => Some("couldn't connect to the server"),
        () if e.is_body() || e.is_decode() => Some("the connection was lost"),
        () => None,
    };
    let known = error.chain().find_map(|e| network(e.downcast_ref()?));
    if let Some(reason) = known {
        return reason.into();
    }
    let text = format!("{error:#}");
    // `… returned 500 …: {"error":{"message":"…"}}`: the message says it
    let json = text.find('{').and_then(|at| {
        let value: serde_json::Value = serde_json::from_str(&text[at..]).ok()?;
        let message = value["error"]["message"].as_str()?;
        Some(format!("{}{message}", &text[..at]))
    });
    let text = json.unwrap_or(text);
    let line = text.lines().next().unwrap_or_default().trim();
    match line.char_indices().nth(200) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_string(),
    }
}

/// A server's error answer. `body` says what is wrong, mostly in JSON
pub(super) fn refused(provider: &str, status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    let message = format!("{provider} returned {status}: {body}");
    match known(status.as_u16(), body) {
        Some(why) => Refused { why, message }.into(),
        None => anyhow::Error::msg(message),
    }
}

fn known(status: u16, body: &str) -> Option<Refusal> {
    let body = body.to_lowercase();
    let says = |phrase: &str| body.contains(phrase);
    let thinking = says("bound to a different conversation")
        || (says("signature") && says("thinking") && says("invalid"));
    if status == 400 && thinking {
        return Some(Refusal::OldThinking);
    }
    // DeepSeek and others that copy the OpenAI API use its words; the first one is Anthropic's
    let long = says("prompt is too long")
        || says("maximum context length")
        || says("context_length_exceeded");
    match status {
        413 => Some(Refusal::TooLong),
        400 | 422 if long => Some(Refusal::TooLong),
        429 | 500..=599 => Some(Refusal::Unavailable),
        _ => None,
    }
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
        return Err(refused(&model.provider, status, &body));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Api;

    #[test]
    fn a_refusal_for_old_thinking_is_told_apart() {
        let why = |status, body: &str| {
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            let error = refused("anthropic", status, body);
            assert!(error.to_string().starts_with("anthropic returned"));
            refusal(&error)
        };
        let bound = "messages.1.content.0: `thinking` block is bound to a different conversation";
        assert_eq!(why(400, bound), Some(Refusal::OldThinking));
        let signature = "messages.1.content.0: Invalid `signature` in `thinking` block";
        assert_eq!(why(400, signature), Some(Refusal::OldThinking));
        assert_eq!(why(400, "max_tokens: too large"), None);
        assert_eq!(why(500, bound), Some(Refusal::Unavailable));
    }

    #[tokio::test]
    async fn an_error_that_may_pass_is_told_apart() {
        for (status, passes) in [
            (400, false),
            (401, false),
            (402, false),
            (404, false),
            (413, false),
            (429, true),
            (500, true),
            (503, true),
            (529, true),
        ] {
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            assert_eq!(may_pass(&refused("test", status, "no")), passes, "{status}");
        }
        // Nobody listens on a port that was just given back
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = port.local_addr().unwrap();
        drop(port);
        let model = Model::new("custom", "test", Api::OpenAiCompletions);
        let request = reqwest::Client::new().post(format!("http://{address}/"));
        assert!(may_pass(&send(request, &model).await.unwrap_err()));
        assert!(!may_pass(&anyhow::anyhow!("no API key")));
    }

    #[test]
    fn a_reason_is_short() {
        let status = reqwest::StatusCode::INTERNAL_SERVER_ERROR;
        let body = r#"{"type":"error","error":{"type":"api_error","message":"Internal error"}}"#;
        let reason = short_reason(&refused("anthropic", status, body));
        assert_eq!(
            reason,
            "anthropic returned 500 Internal Server Error: Internal error"
        );
        let long = short_reason(&anyhow::anyhow!("{}\nsecond line", "x".repeat(500)));
        assert_eq!(long.chars().count(), 201);
    }

    #[test]
    fn a_refusal_for_length_is_told_apart() {
        for (status, body, long) in [
            (
                400,
                "prompt is too long: 1000209 tokens > 1000000 maximum",
                true,
            ),
            // DeepSeek, 2026-12-23
            (
                400,
                r#"{"error":{"message":"This model's maximum context length is 1048576 tokens. However, you requested 1150413 tokens (1150008 in the messages, 405 in the completion). Please reduce the length of the messages or completion.","type":"invalid_request_error","param":null,"code":"invalid_request_error"}}"#,
                true,
            ),
            (422, r#"{"error":{"code":"context_length_exceeded"}}"#, true),
            (413, "", true),
            (400, "max_tokens: 500000 > 128000", false),
            (429, "prompt is too long", false),
        ] {
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            let found = refusal(&refused("test", status, body)) == Some(Refusal::TooLong);
            assert_eq!(found, long, "{status} {body}");
        }
    }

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
