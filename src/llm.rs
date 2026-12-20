//! 和大模型说话的统一层。
//!
//! 上层（App，以后是 agent）只认识这里的类型：Message、Context、StreamEvent……
//! 每家模型的 JSON 格式差异都关在各自的适配器里。适配器按“协议”分，不按“公司”分：
//! DeepSeek、Kimi、Ollama 说的都是 OpenAI Chat Completions 协议，
//! 区别只是模型表里的一份配置（地址、密钥、小怪癖）；Claude 说的是 Anthropic Messages 协议。

mod anthropic;
mod http;
mod model;
mod openai;
mod sse;
mod stream;
mod types;

pub use model::{Api, DEFAULT_MODEL, MODELS, Model, find};
pub use stream::{EventStream, StreamEvent};
pub use types::*;

/// 一个协议的适配器：把统一类型转成这家的请求，把响应转回统一事件。
///
/// stream 是普通 fn 而不是 async fn：trait 里的 async fn 没法做成 `dyn Provider`
/// （编译器不知道返回的 Future 有多大），而我们要按模型配置在运行时挑适配器。
/// 返回一个具体类型 EventStream 就没有这个问题
pub trait Provider: Send + Sync {
    /// 同步部分把 ctx 转成请求 JSON（所以可以借用 ctx），
    /// 真正的网络请求在后台任务里跑，结果从 EventStream 出来。
    /// 要在 tokio 运行时里调用
    fn stream(&self, model: &'static Model, ctx: &Context) -> EventStream;
}

/// 模型配置里写了用哪种协议，这里找到对应的适配器
pub fn provider_for(api: &Api) -> &'static dyn Provider {
    match api {
        Api::OpenAiCompletions => &*openai::PROVIDER,
        Api::AnthropicMessages => &*anthropic::PROVIDER,
    }
}
