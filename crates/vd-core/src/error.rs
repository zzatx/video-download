use thiserror::Error;

/// 统一的错误类型。
#[derive(Debug, Error)]
pub enum VdError {
    #[error("网络请求失败：{0}")]
    Http(#[from] reqwest::Error),

    /// 连接或读取超时。重试 [`crate::download::TIMEOUT_RETRIES`] 次仍然超时才停下。
    #[error("连接超时，已停止下载：{0}（已重试 {retries} 次，进度已保留，可稍后续传）", retries = crate::download::TIMEOUT_RETRIES)]
    Timeout(String),

    #[error("解析失败：{0}")]
    Parse(String),

    #[error("需要登录才能获取该内容：{0}")]
    AuthRequired(String),

    #[error("暂不支持该链接：{0}")]
    Unsupported(String),

    #[error("没有找到可用的清晰度或格式")]
    NoFormat,

    #[error("外部程序 {program} 执行失败：{message}")]
    Process { program: String, message: String },

    #[error("缺少依赖程序：{0}")]
    MissingDependency(String),

    #[error("任务已取消")]
    Cancelled,

    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Other(String),
}

impl VdError {
    pub fn parse(msg: impl Into<String>) -> Self {
        VdError::Parse(msg.into())
    }

    pub fn other(msg: impl Into<String>) -> Self {
        VdError::Other(msg.into())
    }

    pub fn auth(msg: impl Into<String>) -> Self {
        VdError::AuthRequired(msg.into())
    }

    /// 是否属于「需要登录」类错误，界面据此提示用户登录。
    pub fn is_auth_required(&self) -> bool {
        matches!(self, VdError::AuthRequired(_))
    }

    /// 是否为超时。超时按用户要求直接停下，不重试。
    pub fn is_timeout(&self) -> bool {
        matches!(self, VdError::Timeout(_))
    }

    /// 把 reqwest 错误转成统一错误，超时单独归类。
    pub fn from_reqwest(err: reqwest::Error) -> Self {
        if err.is_timeout() {
            VdError::Timeout(err.to_string())
        } else {
            VdError::Http(err)
        }
    }
}

pub type Result<T> = std::result::Result<T, VdError>;
