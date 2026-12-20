//! 模型表：每个模型用哪种协议、发到哪、密钥在哪个环境变量。
//!
//! 先写死在代码里，够用也最好理解；以后需要用户自定义模型再加配置文件。
//! 上下文长度、价格这些等第一次用到时再照官方文档补上

/// 协议。一种协议对应一个适配器
#[derive(Debug)]
pub enum Api {
    /// OpenAI Chat Completions 以及各家的兼容接口
    OpenAiCompletions,
}

/// “兼容 OpenAI”的各家在细节上不一样，差异写在这里，
/// 适配器按它调整，而不是到处写 if provider == "deepseek"
#[derive(Debug)]
pub struct Compat {
    /// 思考内容放在 assistant 消息的哪个字段里。DeepSeek 是 reasoning_content
    pub reasoning_field: Option<&'static str>,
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
    pub compat: Compat,
}

const DEEPSEEK_COMPAT: Compat = Compat {
    reasoning_field: Some("reasoning_content"),
};

/// 程序里一直存在的静态数据：到处传 &'static Model，不用 clone，也不用管生命周期
pub static MODELS: &[Model] = &[
    Model {
        provider: "deepseek",
        id: "deepseek-flash",
        api: Api::OpenAiCompletions,
        base_url: "https://api.deepseek.com",
        api_key_env: "DEEPSEEK_API_KEY",
        compat: DEEPSEEK_COMPAT,
    },
    Model {
        provider: "deepseek",
        id: "deepseek-v4-pro",
        api: Api::OpenAiCompletions,
        base_url: "https://api.deepseek.com",
        api_key_env: "DEEPSEEK_API_KEY",
        compat: DEEPSEEK_COMPAT,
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
