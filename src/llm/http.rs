//! 两个适配器共用的 HTTP 小工具。

use anyhow::{Context as _, bail};

use super::model::Model;

/// 从模型配置里写的环境变量读 API key
pub fn api_key(model: &Model) -> anyhow::Result<String> {
    std::env::var(model.api_key_env)
        .with_context(|| format!("没有设置环境变量 {}", model.api_key_env))
}

/// 发请求。出错时（key 不对、余额不足、参数不对……）服务器会在响应体里说明原因，读出来一起报
pub async fn send(
    request: reqwest::RequestBuilder,
    model: &Model,
) -> anyhow::Result<reqwest::Response> {
    let response = request.send().await.context("请求发不出去")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!("{} 返回 {status}: {body}", model.provider);
    }
    Ok(response)
}
