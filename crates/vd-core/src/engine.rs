use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::auth::Credentials;
use crate::download::CancelToken;
use crate::model::{MediaFormat, MediaInfo};
use crate::Result;

/// 下载进度回调：已下载字节数、总字节数（可能未知）。
pub type ProgressFn = Arc<dyn Fn(u64, Option<u64>) + Send + Sync>;

/// 解析引擎。
#[async_trait]
pub trait Engine: Send + Sync {
    /// 引擎 ID，用于在界面上区分结果来源。
    fn id(&self) -> &'static str;

    /// 展示名。
    fn display_name(&self) -> &'static str;

    /// 是否能处理该链接。
    fn supports(&self, url: &str) -> bool;

    /// 解析出媒体信息与可用格式。
    async fn probe(&self, url: &str, creds: Option<&Credentials>) -> Result<MediaInfo>;
}

/// 实际把某个流落到磁盘上的下载器。
#[async_trait]
pub trait Downloader: Send + Sync {
    /// 把 `format` 下载到 `dir` 目录，文件名前缀为 `stem`。
    ///
    /// 返回最终写出的文件路径。实现可以自行决定扩展名。
    async fn fetch(
        &self,
        format: &MediaFormat,
        dir: &Path,
        stem: &str,
        cancel: &CancelToken,
        on_progress: ProgressFn,
    ) -> Result<PathBuf>;
}
