//! Small HTTP helpers shared by both adapters.

use std::time::Duration;

use anyhow::bail;

use super::model::Model;
use super::retry::{Kind, Trouble, display_name};

/// The client of an adapter. A connection that is dead, because a laptop slept or its network is another one now, has to
/// be noticed: nobody waits for a reply on it for ever
pub(super) fn client() -> reqwest::Client {
    let builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .http2_keep_alive_interval(Duration::from_secs(30))
        .http2_keep_alive_timeout(Duration::from_secs(20));
    builder.build().unwrap_or_default()
}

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

/// Get the key for a request. The Anthropic adapter can still try the signed-in account without one.
pub fn api_key(model: &Model) -> anyhow::Result<String> {
    match key(model) {
        Some(key) => Ok(key.value),
        None => bail!(model.no_key()),
    }
}

/// A refusal capy can do something about, besides waiting ([`Trouble`]). Everything else stays a text for the user
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Claude's signed thinking belongs to the system prompt, the tools and the messages before it, and one of them is
    /// different now. The rest of the conversation is fine
    /// https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks
    OldThinking,
    /// The conversation doesn't fit the model's context window
    TooLong,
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

/// An error the server reports in the middle of a reply that began well
pub(super) fn reported(model: &Model, kind: Kind, message: String, said: &str) -> anyhow::Error {
    Trouble {
        kind,
        who: display_name(&model.provider).into(),
        message,
        detail: Some(first_words(said)),
        after: None,
        source: None,
    }
    .into()
}

/// The network failed. `message` says at what
pub(super) fn network(model: &Model, message: &str, source: reqwest::Error) -> anyhow::Error {
    let kind = match () {
        () if source.is_builder() => {
            return anyhow::Error::new(source).context(message.to_string());
        }
        () if source.is_connect() => Kind::CantConnect,
        () if source.is_timeout() => Kind::Slow,
        () => Kind::Lost,
    };
    // The last cause says it: "Connection refused (os error 61)"
    let mut cause: &dyn std::error::Error = &source;
    while let Some(next) = cause.source() {
        cause = next;
    }
    Trouble {
        kind,
        who: display_name(&model.provider).into(),
        message: message.into(),
        detail: Some(first_words(&cause.to_string())),
        after: None,
        source: Some(source),
    }
    .into()
}

/// The server closed the connection in good order, but there was no reply
pub(super) fn no_reply(model: &Model) -> anyhow::Error {
    Trouble {
        kind: Kind::Lost,
        who: display_name(&model.provider).into(),
        message: "the connection closed before the reply began".into(),
        detail: None,
        after: None,
        source: None,
    }
    .into()
}

/// Whether the answer is a stream of events, as far as the server says. A web page in its place isn't a reply that
/// got lost
pub(super) fn is_stream(response: &reqwest::Response) -> bool {
    let kind = response.headers().get(reqwest::header::CONTENT_TYPE);
    kind.is_none_or(|kind| kind.as_bytes().starts_with(b"text/event-stream"))
}

/// An error in a few words, for a line that only names the reason. The log has all of it
pub fn short_reason(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    // `… returned 500 …: {"error":{"message":"…"}}`: the message says it
    let text = match text.find('{').and_then(|at| Some((at, said(&text[at..])?))) {
        Some((at, message)) => format!("{}{message}", &text[..at]),
        None => text,
    };
    first_words(&text)
}

/// The message in a server's error answer
fn said(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = &value["error"];
    let message = error["message"].as_str().or(error.as_str());
    message.or(value["message"].as_str()).map(str::to_string)
}

fn first_words(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default().trim();
    match line.char_indices().nth(200) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_string(),
    }
}

/// What a server's answer says about asking again
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Hints {
    /// `retry-after`
    pub after: Option<Duration>,
    /// `x-should-retry`
    pub again: Option<bool>,
}

impl Hints {
    fn of(headers: &reqwest::header::HeaderMap) -> Self {
        let text = |name: &str| headers.get(name)?.to_str().ok().map(str::trim);
        // Seconds. It could be a date, but no provider sends one
        let seconds = text("retry-after").and_then(|s| s.parse::<f64>().ok());
        Self {
            after: seconds.and_then(|s| Duration::try_from_secs_f64(s).ok()),
            again: text("x-should-retry").and_then(|s| s.parse().ok()),
        }
    }
}

/// `502 Bad Gateway`, and only the number of one without a name: by itself it says `520 <unknown status code>`
pub fn status_text(status: reqwest::StatusCode) -> String {
    let name = match status.as_u16() {
        // Not one of HTTP's own, but several providers use it
        529 => Some("Overloaded"),
        _ => status.canonical_reason(),
    };
    match name {
        Some(name) => format!("{} {name}", status.as_u16()),
        None => status.as_u16().to_string(),
    }
}

/// A server's error answer. `body` says what is wrong, mostly in JSON
pub(super) fn refused(
    provider: &str,
    status: reqwest::StatusCode,
    body: &str,
    hints: Hints,
) -> anyhow::Error {
    let code = status.as_u16();
    let named = status_text(status);
    let message = format!("{provider} returned {named}: {body}");
    if let Some(why) = known(code, body) {
        return Refused { why, message }.into();
    }
    let Some(kind) = passing(provider, code, body, hints.again) else {
        return anyhow::Error::msg(message);
    };
    // A web page says nothing in a line
    let plain = || Some(body.to_string()).filter(|body| !body.trim_start().starts_with('<'));
    let said = said(body).or_else(plain).map(|said| first_words(&said));
    let detail = match said.filter(|said| !said.is_empty()) {
        Some(said) => format!("{code}: {said}"),
        None => named,
    };
    Trouble {
        kind,
        who: display_name(provider).into(),
        message,
        detail: Some(detail),
        after: hints.after,
        source: None,
    }
    .into()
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
        _ => None,
    }
}

/// Whether the same request may work in a moment, and what is wrong until then
fn passing(provider: &str, status: u16, body: &str, again: Option<bool>) -> Option<Kind> {
    let body = body.to_lowercase();
    // The user's own limit on spending, or an empty account. Both come as 429 and don't pass
    let money = ["enforced_spend_limit_reached", "insufficient_quota"];
    if again == Some(false) || money.iter().any(|code| body.contains(code)) {
        return None;
    }
    let kind = match status {
        529 => Kind::Overloaded,
        // https://api-docs.deepseek.com/quick_start/error_codes
        503 if provider == "deepseek" => Kind::Overloaded,
        429 | 500..=599 if body.contains("overloaded") => Kind::Overloaded,
        429 => Kind::RateLimit,
        408 | 504 => Kind::Slow,
        500..=599 => Kind::Server(Some(status)),
        _ if again == Some(true) => Kind::Server(Some(status)),
        _ => return None,
    };
    Some(kind)
}

/// Send a request. On failure (wrong key, no balance, bad parameters...) the server explains why in the body, so read it and include it in the error
pub async fn send(
    request: reqwest::RequestBuilder,
    model: &Model,
) -> anyhow::Result<reqwest::Response> {
    let sent = request.send().await;
    let response = sent.map_err(|e| network(model, "could not send the request", e))?;
    let status = response.status();
    if !status.is_success() {
        let hints = Hints::of(response.headers());
        let mut body = response.text().await.unwrap_or_default();
        // A compatible endpoint may echo a rejected credential in its error.
        if let Some(key) = key(model) {
            body = body.replace(&key.value, "[redacted]");
        }
        return Err(refused(&model.provider, status, &body, hints));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Api;
    use crate::llm::retry::trouble;

    fn answer(provider: &str, status: u16, body: &str, hints: Hints) -> anyhow::Error {
        let status = reqwest::StatusCode::from_u16(status).unwrap();
        refused(provider, status, body, hints)
    }

    #[test]
    fn a_refusal_for_old_thinking_is_told_apart() {
        let why = |status, body: &str| {
            let error = answer("anthropic", status, body, Hints::default());
            assert!(error.to_string().starts_with("anthropic returned"));
            refusal(&error)
        };
        let bound = "messages.1.content.0: `thinking` block is bound to a different conversation";
        assert_eq!(why(400, bound), Some(Refusal::OldThinking));
        let signature = "messages.1.content.0: Invalid `signature` in `thinking` block";
        assert_eq!(why(400, signature), Some(Refusal::OldThinking));
        assert_eq!(why(400, "max_tokens: too large"), None);
        assert_eq!(why(500, bound), None);
    }

    #[tokio::test]
    async fn an_error_that_may_pass_is_told_apart() {
        let limit = r#"{"error":{"type":"rate_limit_error","message":"no","details":{"error_code":"enforced_spend_limit_reached"}}}"#;
        let quota = r#"{"error":{"message":"no","code":"insufficient_quota"}}"#;
        let engine = r#"{"error":{"message":"The engine is currently overloaded"}}"#;
        let server = |status| Some(Kind::Server(Some(status)));
        for (status, body, kind) in [
            (400, "no", None),
            (401, "no", None),
            (402, "no", None),
            (403, "no", None),
            (404, "no", None),
            (413, "no", None),
            (408, "no", Some(Kind::Slow)),
            (429, "no", Some(Kind::RateLimit)),
            (429, engine, Some(Kind::Overloaded)),
            (429, limit, None),
            (429, quota, None),
            (500, "no", server(500)),
            (502, "<html>\nbad gateway", server(502)),
            (503, "no", server(503)),
            (504, "no", Some(Kind::Slow)),
            (529, "no", Some(Kind::Overloaded)),
        ] {
            let error = answer("test", status, body, Hints::default());
            let found = trouble(&error).map(|trouble| trouble.kind);
            assert_eq!(found, kind, "{status} {body}");
        }
        let busy = answer("deepseek", 503, "no", Hints::default());
        assert_eq!(trouble(&busy).unwrap().reason(), "DeepSeek is overloaded");
        // The server knows it better
        for (status, again) in [(500, false), (409, true)] {
            let hints = Hints {
                again: Some(again),
                after: None,
            };
            let error = answer("test", status, "no", hints);
            assert_eq!(trouble(&error).is_some(), again);
        }
        // Nobody listens on a port that was just given back
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = port.local_addr().unwrap();
        drop(port);
        let model = Model::new("custom", "test", Api::OpenAiCompletions);
        let error = send(client().post(format!("http://{address}/")), &model).await;
        let error = error.unwrap_err();
        let trouble = trouble(&error).unwrap();
        assert_eq!(trouble.reason(), "Can't reach custom");
        assert!(trouble.detail.is_some());
        // An address that is none
        let error = send(client().post("nowhere"), &model).await.unwrap_err();
        assert!(super::super::retry::trouble(&error).is_none(), "{error:#}");
    }

    #[test]
    fn a_status_without_a_name_is_only_its_number() {
        let text = |code| status_text(reqwest::StatusCode::from_u16(code).unwrap());
        assert_eq!(text(502), "502 Bad Gateway");
        assert_eq!(text(529), "529 Overloaded");
        assert_eq!(text(520), "520");
    }

    #[test]
    fn what_the_server_said_is_in_the_details() {
        let said = |status, body: &str| {
            let error = answer("anthropic", status, body, Hints::default());
            assert!(!format!("{error:#}").contains("unknown"), "{error:#}");
            trouble(&error).unwrap().detail.clone().unwrap()
        };
        let body = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        assert_eq!(said(529, body), "529: Overloaded");
        assert_eq!(said(529, ""), "529 Overloaded");
        assert_eq!(said(502, "<html>\n<title>"), "502 Bad Gateway");
        assert_eq!(said(520, ""), "520");
        assert_eq!(said(500, "oops\nmore"), "500: oops");
    }

    #[test]
    fn the_answers_hints_are_read() {
        let hints = |name: &'static str, value: &str| {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(name, value.parse().unwrap());
            let hints = Hints::of(&headers);
            (hints.after.map(|after| after.as_secs()), hints.again)
        };
        assert_eq!(hints("retry-after", "17"), (Some(17), None));
        assert_eq!(hints("retry-after", "-1"), (None, None));
        let date = "Fri, 25 Dec 2026 10:00:00 GMT";
        assert_eq!(hints("retry-after", date), (None, None));
        assert_eq!(hints("x-should-retry", "false"), (None, Some(false)));
    }

    #[test]
    fn a_reason_is_short() {
        let body = r#"{"type":"error","error":{"type":"api_error","message":"Bad request"}}"#;
        let reason = short_reason(&answer("anthropic", 400, body, Hints::default()));
        assert_eq!(reason, "anthropic returned 400 Bad Request: Bad request");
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
            let error = answer("test", status, body, Hints::default());
            let found = refusal(&error) == Some(Refusal::TooLong);
            assert_eq!(found, long, "{status} {body}");
        }
    }

    #[test]
    fn missing_key_error_names_the_configured_source() {
        let mut model = Model::new("custom", "test", Api::AnthropicMessages);
        model.api_key_env = Some("CAPY_TEST_UNSET_E9366AFD1E41".into());
        let message = api_key(&model).unwrap_err().to_string();
        assert!(message.contains("CAPY_TEST_UNSET_E9366AFD1E41"));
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
