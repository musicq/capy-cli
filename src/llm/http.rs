//! Small HTTP helpers shared by both adapters.

use anyhow::{Context as _, bail};

use super::model::Model;

/// Read the API key from the environment variable named in the model config
pub fn api_key(model: &Model) -> anyhow::Result<String> {
    std::env::var(model.api_key_env)
        .with_context(|| format!("environment variable {} is not set", model.api_key_env))
}

/// Send a request. On failure (wrong key, no balance, bad parameters...) the server explains why in the body, so read it and include it in the error
pub async fn send(
    request: reqwest::RequestBuilder,
    model: &Model,
) -> anyhow::Result<reqwest::Response> {
    let response = request.send().await.context("could not send the request")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!("{} returned {status}: {body}", model.provider);
    }
    Ok(response)
}
