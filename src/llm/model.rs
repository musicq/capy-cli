//! 模型表：每个模型用哪种协议、发到哪、密钥在哪个环境变量。
//!
//! 先写死在代码里，够用也最好理解；以后需要用户自定义模型再加配置文件。
//! 上下文长度、价格这些等第一次用到时再照官方文档补上

/// 协议。一种协议对应一个适配器
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Api {
    /// OpenAI Chat Completions 以及各家的兼容接口
    OpenAiCompletions,
    /// Anthropic Messages（Claude）
    AnthropicMessages,
}

/// 同一个协议下各家、各模型在细节上的差异写在这里，
/// 适配器按它调整，而不是到处写 if provider == "deepseek"
#[derive(Debug)]
pub struct Compat {
    /// OpenAI 兼容：思考内容放在 assistant 消息的哪个字段里。DeepSeek 是 reasoning_content
    pub reasoning_field: Option<&'static str>,
    /// Anthropic：被安全策略拒绝时，让服务器自动换一个模型接着回答（fallbacks: "default"）
    pub refusal_fallbacks: bool,
}

#[derive(Debug)]
pub struct Model {
    /// 厂商，和 id 合起来是 "deepseek/deepseek-flash"
    pub provider: &'static str,
    /// 发给 API 的模型名
    pub id: &'static str,
    pub api: Api,
    pub base_url: &'static str,
    /// API key 从哪个环境变量读
    pub api_key_env: &'static str,
    /// 每次请求的输出上限。None = 不发，用服务器默认值（Anthropic 必须发）
    pub max_tokens: Option<u32>,
    /// 思考强度。None = 不发，用服务器默认值
    pub effort: Option<&'static str>,
    /// 能不能看懂图片。不能的话发图前就拦下来，别等 API 报个看不懂的错
    pub vision: bool,
    pub compat: Compat,
}

const DEEPSEEK_COMPAT: Compat = Compat {
    reasoning_field: Some("reasoning_content"),
    refusal_fallbacks: false,
};

/// 程序里一直存在的静态数据：到处传 &'static Model，不用 clone，也不用管生命周期
pub static MODELS: &[Model] = &[
    Model {
        provider: "deepseek",
        id: "deepseek-flash",
        api: Api::OpenAiCompletions,
        base_url: "https://api.deepseek.com",
        api_key_env: "DEEPSEEK_API_KEY",
        max_tokens: None,
        // DeepSeek 默认开思考、强度 high
        effort: None,
        // Flash 能看图（api-docs.deepseek.com/guides/vision）：用户消息里放 image_url 块，
        // url 是 data:image/png;base64,... 这种 data URL，和 openai.rs 里拼的一样
        vision: true,
        compat: DEEPSEEK_COMPAT,
    },
    Model {
        provider: "deepseek",
        // 文档里只写了 Flash 支持图片，Pro 先当作不支持
        id: "deepseek-v4-pro",
        api: Api::OpenAiCompletions,
        base_url: "https://api.deepseek.com",
        api_key_env: "DEEPSEEK_API_KEY",
        max_tokens: None,
        // DeepSeek 默认开思考、强度 high
        effort: None,
        vision: false,
        compat: DEEPSEEK_COMPAT,
    },
    Model {
        provider: "anthropic",
        id: "claude-opus-5-5",
        api: Api::AnthropicMessages,
        base_url: "https://api.anthropic.com",
        // 没设置的话，适配器会试试 `ant auth login` 登录的账号
        api_key_env: "ANTHROPIC_API_KEY",
        max_tokens: Some(64_000),
        // 这个模型默认是 medium，写代码用 high 更稳
        effort: Some("high"),
        vision: true,
        compat: Compat {
            reasoning_field: None,
            refusal_fallbacks: true,
        },
    },
];

pub const DEFAULT_MODEL: &str = "deepseek/deepseek-flash";

/// 按 "厂商/模型名" 找模型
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
