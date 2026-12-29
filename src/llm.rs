//! The unified layer for talking to LLMs.
//!
//! The layers above (App, then agent) only know the types here: Message, Context, StreamEvent...
//! Each vendor's JSON quirks stay inside its adapter. Adapters are split by protocol, not by company:
//! DeepSeek, Kimi and Ollama all speak the OpenAI Chat Completions protocol,
//! and differ only in their entry in the model table (URL, key, small quirks); Claude speaks the Anthropic Messages protocol.

mod anthropic;
mod config;
mod entries;
mod http;
mod model;
mod no_key;
mod openai;
mod retry;
/// The test provider behind CAPY_TEST_LLM_SCRIPT (docs/testing.md). Public so in-process tests can make scripted models
pub mod scripted;
mod sse;
mod stream;
mod types;

pub use config::{CompactionConfig, Notify, REGISTRY, Registry, TuiConfig};
pub use http::{Refusal, WebApi, refusal, short_reason, status_text};
#[cfg(test)]
pub use model::DEFAULT_MODEL;
pub use model::{Api, Model, Price};
pub use no_key::{NoKey, Variable};
pub use retry::{GaveUp, RetryInfo, Tries, Until, in_words, trouble};
pub use stream::{EventStream, StreamEvent};
pub use types::*;

#[cfg(test)]
pub fn find(name: &str) -> Option<&'static Model> {
    REGISTRY.find(name)
}

/// The adapter for one protocol: turns the unified types into that protocol's request, and the response back into unified events.
///
/// stream is a plain fn, not an async fn: an async fn in a trait can't be used as `dyn Provider`
/// (the compiler doesn't know how big the returned Future is), and we pick the adapter at runtime from the model config.
/// Returning the concrete type EventStream avoids the problem
pub trait Provider: Send + Sync {
    /// The synchronous part turns ctx into the request JSON (so it can borrow ctx);
    /// the actual network request runs in a background task and its results come out of the EventStream.
    /// Must be called inside a tokio runtime
    fn stream(&self, model: &'static Model, ctx: &Context) -> EventStream;
}

/// The model config names the protocol; find the matching adapter here
pub fn provider_for(api: &Api) -> &'static dyn Provider {
    match api {
        Api::OpenAiCompletions => &*openai::PROVIDER,
        Api::AnthropicMessages => &*anthropic::PROVIDER,
        Api::Scripted => &*scripted::PROVIDER,
    }
}
