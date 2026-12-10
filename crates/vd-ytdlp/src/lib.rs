//! yt-dlp 引擎：作为 sidecar 调用，覆盖 1000+ 站点。

mod parse;

use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use vd_core::auth::{CredentialStore, Credentials};
use vd_core::download::{CancelToken, DEFAULT_THREADS, MAX_THREADS};
use vd_core::engine::{Downloader, Engine, ProgressFn};
use vd_core::model::{MediaFormat, MediaInfo, Site, safe_token};
use vd_core::{paths, Result, VdError};

/// 进度行前缀，配合 `--progress-template` 使用。
const PROGRESS_PREFIX: &str = "VDPROGRESS";

/// yt-dlp 解析引擎。
pub struct YtDlpEngine {
    bin: PathBuf,
}

impl YtDlpEngine {
    pub fn new() -> Result<Self> {
        Ok(Self {
            bin: paths::require_binary("yt-dlp")?,
        })
    }

    pub fn bin(&self) -> &Path {
        &self.bin
    }
}

#[async_trait]
impl Engine for YtDlpEngine {
    fn id(&self) -> &'static str {
        "ytdlp"
    }

    fn display_name(&self) -> &'static str {
        "yt-dlp"
    }

    fn supports(&self, _url: &str) -> bool {
        true
    }

    async fn probe(&self, url: &str, creds: Option<&Credentials>) -> Result<MediaInfo> {
        let mut command = Command::new(&self.bin);
        command.args([
            "--dump-single-json",
            "--no-playlist",
            "--no-warnings",
            "--no-progress",
            "--socket-timeout",
            "30",
        ]);

        if let Some(creds) = creds.filter(|c| !c.is_empty()) {
            let store = CredentialStore::new();
            let file = store.write_cookie_file(creds, Site::from_url(url).cookie_domain())?;
            command.arg("--cookies").arg(file);
        }

        command.arg(url);

        let output = command.output().await.map_err(|e| VdError::Process {
            program: "yt-dlp".into(),
            message: format!("无法启动：{e}"),
        })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(classify_error(&stderr));
        }

        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).map_err(|e| {
                VdError::parse(format!("yt-dlp 输出不是合法 JSON：{e}"))
            })?;

        parse::parse_info(&json, url)
    }
}

/// 把 yt-dlp 的报错归类，登录类错误要单独提示用户。
fn classify_error(stderr: &str) -> VdError {
    let lower = stderr.to_lowercase();
    // 抖音：yt-dlp 上游要求「实时生成的新鲜 Cookie」，静态 Cookie 文件不满足，
    // 属于上游限制而不是账号问题，给出可操作的提示。
    if lower.contains("fresh cookies") {
        return VdError::other(
            "yt-dlp 解析抖音受限：上游要求实时生成的新鲜 Cookie，保存的登录凭据不满足。\
             请改用自研引擎解析抖音链接。"
                .to_string(),
        );
    }
    let auth_markers = [
        "login required",
        "log in",
        "cookies",
        "private video",
        "members-only",
        "需要登录",
        "大会员",
        "账号",
        "sign in",
    ];
    if auth_markers.iter().any(|marker| lower.contains(marker)) {
        return VdError::auth(format!("yt-dlp：{}", tail_lines(stderr, 4)));
    }
    VdError::Process {
        program: "yt-dlp".into(),
        message: tail_lines(stderr, 6),
    }
}

fn tail_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].join(" | ")
}

/// yt-dlp 下载器：按格式 ID 让 yt-dlp 负责取流（支持 HLS/DASH 分片）。
pub struct YtDlpDownloader {
    bin: PathBuf,
    source_url: String,
    cookie_file: Option<PathBuf>,
    threads: usize,
}

impl YtDlpDownloader {
    pub fn new(source_url: impl Into<String>, creds: Option<&Credentials>) -> Result<Self> {
        Self::with_options(source_url, creds, DEFAULT_THREADS)
    }

    /// 指定凭据与并发分片数（对应 yt-dlp 的 `--concurrent-fragments`）。
    pub fn with_options(
        source_url: impl Into<String>,
        creds: Option<&Credentials>,
        threads: usize,
    ) -> Result<Self> {
        let source_url = source_url.into();
        let cookie_file = match creds.filter(|c| !c.is_empty()) {
            Some(creds) => {
                let store = CredentialStore::new();
                Some(store.write_cookie_file(creds, Site::from_url(&source_url).cookie_domain())?)
            }
            None => None,
        };
        Ok(Self {
            bin: paths::require_binary("yt-dlp")?,
            source_url,
            cookie_file,
            threads: threads.clamp(1, MAX_THREADS),
        })
    }
}

#[async_trait]
impl Downloader for YtDlpDownloader {
    async fn fetch(
        &self,
        format: &MediaFormat,
        dir: &Path,
        stem: &str,
        cancel: &CancelToken,
        on_progress: ProgressFn,
    ) -> Result<PathBuf> {
        let mut command = Command::new(&self.bin);
        command.args([
            "--no-playlist",
            "--no-warnings",
            "--newline",
            "--no-color",
            // 断点续传：临时目录跨运行保留，.part 会被接着下。
            "--continue",
            // 超时重试 6 次，仍然失败就停下；重新下载会自动续传。
            "--retries",
            "6",
            "--fragment-retries",
            "6",
            "--socket-timeout",
            "30",
        ]);
        command
            .arg("--concurrent-fragments")
            .arg(self.threads.to_string());
        command.arg("--progress-template").arg(format!(
            "download:{PROGRESS_PREFIX} %(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s"
        ));
        command.arg("-f").arg(&format.id);
        // 带上格式 ID，避免不同清晰度共用同一个临时文件。
        let prefix = format!("{stem}-{}", safe_token(&format.id));
        command
            .arg("-o")
            .arg(dir.join(format!("{prefix}.%(ext)s")));

        if let Some(file) = &self.cookie_file {
            command.arg("--cookies").arg(file);
        }
        command.arg(&self.source_url);

        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|e| VdError::Process {
            program: "yt-dlp".into(),
            message: format!("无法启动：{e}"),
        })?;

        let stderr_handle = child.stderr.take().map(|stderr| {
            tokio::spawn(async move {
                let mut buf = String::new();
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    buf.push_str(&line);
                    buf.push('\n');
                }
                buf
            })
        });

        if let Some(stdout) = child.stdout.take() {
            let mut lines = BufReader::new(stdout).lines();
            loop {
                if cancel.is_cancelled() {
                    let _ = child.kill().await;
                    return Err(VdError::Cancelled);
                }
                let next = tokio::select! {
                    line = lines.next_line() => line,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(400)) => continue,
                };
                match next {
                    Ok(Some(line)) => {
                        if let Some((downloaded, total)) = parse_progress(&line) {
                            on_progress(downloaded, total);
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        let _ = child.kill().await;
                        return Err(VdError::Process {
                            program: "yt-dlp".into(),
                            message: format!("读取输出失败：{err}"),
                        });
                    }
                }
            }
        }

        let status = child.wait().await.map_err(|e| VdError::Process {
            program: "yt-dlp".into(),
            message: format!("等待结束失败：{e}"),
        })?;

        let stderr = match stderr_handle {
            Some(handle) => handle.await.unwrap_or_default(),
            None => String::new(),
        };

        if cancel.is_cancelled() {
            return Err(VdError::Cancelled);
        }

        if !status.success() {
            return Err(classify_error(&stderr));
        }

        find_output(dir, &prefix)
    }
}

/// 解析 `VDPROGRESS 下载量|总量|估算总量`。
fn parse_progress(line: &str) -> Option<(u64, Option<u64>)> {
    let index = line.find(PROGRESS_PREFIX)?;
    let payload = line[index + PROGRESS_PREFIX.len()..].trim();
    let mut parts = payload.split('|');
    let downloaded = parse_number(parts.next()?)?;
    let total = parts
        .next()
        .and_then(parse_number)
        .or_else(|| parts.next().and_then(parse_number));
    Some((downloaded, total))
}

fn parse_number(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "NA" || trimmed == "None" {
        return None;
    }
    trimmed.parse::<f64>().ok().map(|v| v as u64)
}

/// 在目录里找到 yt-dlp 实际写出的文件。
fn find_output(dir: &Path, prefix: &str) -> Result<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(&format!("{prefix}.")) {
            continue;
        }
        // 跳过未完成的临时文件。
        if name.ends_with(".part") || name.ends_with(".ytdl") || name.ends_with(".temp") {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if best.as_ref().map(|(t, _)| modified >= *t).unwrap_or(true) {
            best = Some((modified, path));
        }
    }

    best.map(|(_, path)| path)
        .ok_or_else(|| VdError::other("yt-dlp 没有产出文件"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_progress_line() {
        let line = "VDPROGRESS 1048576|2097152|NA";
        assert_eq!(parse_progress(line), Some((1_048_576, Some(2_097_152))));
    }

    #[test]
    fn parses_progress_without_total() {
        let line = "VDPROGRESS 512|NA|NA";
        assert_eq!(parse_progress(line), Some((512, None)));
    }

    #[test]
    fn ignores_unrelated_lines() {
        assert_eq!(parse_progress("[info] downloading"), None);
    }

    #[test]
    fn detects_auth_errors() {
        let err = classify_error("ERROR: [bilibili] BV1: Login required to view");
        assert!(err.is_auth_required());
    }
}
