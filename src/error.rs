use thiserror::Error;

/// 搜索过程中可能出现、且可由调用方稳定分类的错误。
#[derive(Debug, Error)]
pub enum SearchError {
    #[error("参数错误：{0}")]
    InvalidInput(String),
    #[error("配置错误：{0}")]
    Config(String),
    #[error("网络请求失败：{0}")]
    Network(String),
    #[error("GitHub API 限流：{message}")]
    RateLimited {
        message: String,
        reset_at: Option<String>,
    },
    #[error("GitHub 认证失败：{0}")]
    Authentication(String),
    #[error("GitHub API 错误（HTTP {status}）：{message}")]
    Api { status: u16, message: String },
    #[error("搜索提供方错误：{0}")]
    Provider(String),
    #[error("输出序列化失败：{0}")]
    Serialization(String),
}

impl SearchError {
    /// 文档化的进程退出码，便于子进程及 AI Agent 处理。
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::InvalidInput(_) | Self::Config(_) => 2,
            Self::Network(_) => 3,
            Self::RateLimited { .. } => 4,
            Self::Authentication(_) => 5,
            Self::Api { .. } | Self::Provider(_) => 6,
            Self::Serialization(_) => 1,
        }
    }

    /// 稳定的机器可读错误代码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "invalid_input",
            Self::Config(_) => "configuration_error",
            Self::Network(_) => "network_error",
            Self::RateLimited { .. } => "rate_limited",
            Self::Authentication(_) => "authentication_error",
            Self::Api { .. } => "github_api_error",
            Self::Provider(_) => "provider_error",
            Self::Serialization(_) => "serialization_error",
        }
    }

    pub fn rate_limit_reset(&self) -> Option<&str> {
        match self {
            Self::RateLimited { reset_at, .. } => reset_at.as_deref(),
            _ => None,
        }
    }
}
