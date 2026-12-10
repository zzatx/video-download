//! 自研解析引擎：纯 Rust 实现 B 站与抖音的解析，不依赖任何外部程序。

pub mod bilibili;
pub mod douyin;
pub mod wbi;

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use vd_core::auth::Credentials;
use vd_core::download::{CancelToken, DEFAULT_THREADS, MAX_THREADS, download_file_with};
use vd_core::engine::{Downloader, Engine, ProgressFn};
use vd_core::model::{MediaFormat, MediaInfo, Site, safe_token};
use vd_core::{http, Result, VdError};

/// 自研解析引擎。
pub struct NativeEngine {
    client: reqwest::Client,
}

impl NativeEngine {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: http::client_with_ua(http::DESKTOP_UA)?,
        })
    }
}

#[async_trait]
impl Engine for NativeEngine {
    fn id(&self) -> &'static str {
        "native"
    }

    fn display_name(&self) -> &'static str {
        "自研解析"
    }

    fn supports(&self, url: &str) -> bool {
        matches!(Site::from_url(url), Site::Bilibili | Site::Douyin)
    }

    async fn probe(&self, url: &str, creds: Option<&Credentials>) -> Result<MediaInfo> {
        match Site::from_url(url) {
            Site::Bilibili => bilibili::probe(&self.client, url, creds).await,
            Site::Douyin => douyin::probe(&self.client, url, creds).await,
            other => Err(VdError::Unsupported(format!(
                "自研引擎暂不支持 {}，请改用 yt-dlp 引擎。",
                other.display()
            ))),
        }
    }
}

/// 直链下载器：把解析出的地址直接拉到本地。
#[derive(Clone)]
pub struct NativeDownloader {
    creds: Option<Credentials>,
    threads: usize,
}

impl Default for NativeDownloader {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeDownloader {
    pub fn new() -> Self {
        Self::with_options(None, DEFAULT_THREADS)
    }

    /// 带登录凭据：下载请求会附带 Cookie（部分站点的高清地址需要）。
    pub fn with_credentials(creds: Option<Credentials>) -> Self {
        Self::with_options(creds, DEFAULT_THREADS)
    }

    /// 指定凭据与并发线程数。
    pub fn with_options(creds: Option<Credentials>, threads: usize) -> Self {
        Self {
            creds: creds.filter(|c| !c.is_empty()),
            threads: threads.clamp(1, MAX_THREADS),
        }
    }
}

#[async_trait]
impl Downloader for NativeDownloader {
    async fn fetch(
        &self,
        format: &MediaFormat,
        dir: &Path,
        stem: &str,
        cancel: &CancelToken,
        on_progress: ProgressFn,
    ) -> Result<PathBuf> {
        let primary = format.url.clone().ok_or_else(|| {
            if format.needs_login {
                VdError::auth("该清晰度需要登录后才能下载")
            } else {
                VdError::other("该格式没有可用的下载地址")
            }
        })?;

        // 带上格式 ID，避免同一任务里不同清晰度共用同一个 .part 串档。
        let dest = dir.join(format!(
            "{stem}-{}.{}",
            safe_token(&format.id),
            format.ext
        ));
        let client = http::download_client();

        // 解析阶段用了凭据，下载阶段也带上 Cookie，避免高清地址被拒。
        let mut headers = format.headers.clone();
        if let Some(creds) = &self.creds
            && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("cookie"))
        {
            headers.push(("Cookie".to_string(), creds.cookie_header()));
        }

        let mut candidates = vec![primary];
        candidates.extend(format.backup_urls.iter().cloned());

        let mut last_error = None;
        for candidate in candidates {
            match download_file_with(
                client,
                &candidate,
                &headers,
                &dest,
                cancel,
                on_progress.clone(),
                self.threads,
            )
            .await
            {
                Ok(_) => return Ok(dest),
                Err(VdError::Cancelled) => return Err(VdError::Cancelled),
                // 超时直接停下，不再换备用地址重试。
                Err(err) if err.is_timeout() => return Err(err),
                Err(err) => last_error = Some(err),
            }
        }

        Err(last_error.unwrap_or_else(|| VdError::other("没有可用的下载地址")))
    }
}
