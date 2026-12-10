use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::model::{AudioOutput, Container};
use crate::{paths, Result, VdError};

/// 合成/转码进度回调，参数为 0.0~1.0 的比例。
pub type FractionFn = Arc<dyn Fn(f64) + Send + Sync>;

/// ffmpeg 封装：负责音视频合成、容器转换、音频转码。
#[derive(Clone, Debug)]
pub struct Ffmpeg {
    pub bin: PathBuf,
}

impl Ffmpeg {
    /// 在内置目录或系统 PATH 中定位 ffmpeg。
    pub fn locate() -> Result<Self> {
        Ok(Self {
            bin: paths::require_binary("ffmpeg")?,
        })
    }

    /// 版本信息首行，用于界面展示和排错。
    pub async fn version(&self) -> Result<String> {
        let out = Command::new(&self.bin).arg("-version").output().await?;
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_string())
    }

    /// 把分离的视频流和音频流合成一个文件。
    pub async fn merge(
        &self,
        video: &Path,
        audio: &Path,
        out: &Path,
        container: Container,
        total_secs: Option<f64>,
        on_progress: Option<FractionFn>,
    ) -> Result<()> {
        let mut attempts: Vec<Vec<String>> = Vec::new();
        let v = path_arg(video);
        let a = path_arg(audio);
        let o = path_arg(out);

        match container {
            Container::Mp4 | Container::Mov => {
                attempts.push(
                    vec![
                        "-i", &v, "-i", &a, "-map", "0:v:0", "-map", "1:a:0", "-c", "copy",
                        "-movflags", "+faststart", &o,
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                );
                // MOV 不接受 AV1（ffmpeg 的 mov 封装器只允许 MP4/AVIF 装 AV1），
                // 其它冷门编码也可能直拷失败，因此再准备一套 H.264 + AAC 重编码方案兜底。
                attempts.push(
                    vec![
                        "-i", &v, "-i", &a, "-map", "0:v:0", "-map", "1:a:0", "-c:v", "libx264",
                        "-preset", "medium", "-crf", "20", "-pix_fmt", "yuv420p", "-c:a", "aac",
                        "-b:a", "192k", "-movflags", "+faststart", &o,
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                );
            }
            Container::Avi => {
                // AVI 对 H.264 + AAC 的直接封装支持不稳定，按「视频直拷 → 全量重编码 → 整体直拷」逐级降级。
                attempts.push(
                    vec![
                        "-i", &v, "-i", &a, "-map", "0:v:0", "-map", "1:a:0", "-c:v", "copy",
                        "-c:a", "libmp3lame", "-b:a", "192k", &o,
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                );
                attempts.push(
                    vec![
                        "-i", &v, "-i", &a, "-map", "0:v:0", "-map", "1:a:0", "-c:v", "mpeg4",
                        "-q:v", "3", "-c:a", "libmp3lame", "-b:a", "192k", &o,
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                );
                attempts.push(
                    vec!["-i", &v, "-i", &a, "-map", "0:v:0", "-map", "1:a:0", "-c", "copy", &o]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                );
            }
        }

        self.try_attempts(attempts, total_secs, on_progress, out)
            .await
    }

    /// 把单个文件转成目标容器（不重新编码画面，尽量保持原画质）。
    pub async fn remux(
        &self,
        input: &Path,
        out: &Path,
        container: Container,
        total_secs: Option<f64>,
        on_progress: Option<FractionFn>,
    ) -> Result<()> {
        let i = path_arg(input);
        let o = path_arg(out);
        let mut attempts: Vec<Vec<String>> = Vec::new();

        match container {
            Container::Mp4 | Container::Mov => {
                attempts.push(
                    vec!["-i", &i, "-map", "0", "-c", "copy", "-movflags", "+faststart", &o]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                );
                // 同 merge：直拷失败（如 AV1 进 MOV）时退到 H.264 + AAC 重编码。
                attempts.push(
                    vec![
                        "-i", &i, "-map", "0", "-c:v", "libx264", "-preset", "medium", "-crf",
                        "20", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "192k", "-movflags",
                        "+faststart", &o,
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                );
            }
            Container::Avi => {
                attempts.push(
                    vec!["-i", &i, "-map", "0", "-c:v", "copy", "-c:a", "libmp3lame", "-b:a", "192k", &o]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                );
                attempts.push(
                    vec![
                        "-i", &i, "-map", "0", "-c:v", "mpeg4", "-q:v", "3", "-c:a",
                        "libmp3lame", "-b:a", "192k", &o,
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect(),
                );
                attempts.push(
                    vec!["-i", &i, "-map", "0", "-c", "copy", &o]
                        .into_iter()
                        .map(String::from)
                        .collect(),
                );
            }
        }

        self.try_attempts(attempts, total_secs, on_progress, out)
            .await
    }

    /// 抽出音频并转成指定格式。
    pub async fn convert_audio(
        &self,
        input: &Path,
        out: &Path,
        format: AudioOutput,
        total_secs: Option<f64>,
        on_progress: Option<FractionFn>,
    ) -> Result<()> {
        let i = path_arg(input);
        let o = path_arg(out);

        let codec_args: Vec<&str> = match format {
            AudioOutput::Mp3 => vec!["-c:a", "libmp3lame", "-q:a", "2"],
            AudioOutput::M4a => vec!["-c:a", "aac", "-b:a", "192k"],
            AudioOutput::Wav => vec!["-c:a", "pcm_s16le"],
            AudioOutput::Keep => return Ok(()),
        };

        let mut args = vec!["-i", &i, "-vn", "-map", "0:a:0"];
        args.extend(codec_args);
        args.push(&o);

        self.try_attempts(
            vec![args.into_iter().map(String::from).collect()],
            total_secs,
            on_progress,
            out,
        )
        .await
    }

    /// 依次尝试多套参数，第一套成功即返回。
    async fn try_attempts(
        &self,
        attempts: Vec<Vec<String>>,
        total_secs: Option<f64>,
        on_progress: Option<FractionFn>,
        out: &Path,
    ) -> Result<()> {
        let mut last_error = None;
        for args in attempts {
            match self.exec(&args, total_secs, on_progress.clone()).await {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let _ = tokio::fs::remove_file(out).await;
                    last_error = Some(err);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| VdError::other("ffmpeg 没有可用的处理方案")))
    }

    /// 执行一次 ffmpeg，实时解析 `-progress` 输出。
    async fn exec(
        &self,
        args: &[String],
        total_secs: Option<f64>,
        on_progress: Option<FractionFn>,
    ) -> Result<()> {
        let mut command = Command::new(&self.bin);
        command.args(["-hide_banner", "-nostdin", "-y", "-loglevel", "error"]);
        if on_progress.is_some() {
            command.args(["-progress", "pipe:1", "-nostats"]);
        }
        command.args(args);
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|e| VdError::Process {
            program: "ffmpeg".into(),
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

        if let (Some(stdout), Some(callback)) = (child.stdout.take(), on_progress) {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(value) = line.strip_prefix("out_time_us=")
                    && let Ok(micros) = value.trim().parse::<f64>()
                    && let Some(total) = total_secs.filter(|t| *t > 0.0)
                {
                    callback((micros / 1_000_000.0 / total).clamp(0.0, 1.0));
                }
            }
        }

        let status = child.wait().await.map_err(|e| VdError::Process {
            program: "ffmpeg".into(),
            message: format!("等待结束失败：{e}"),
        })?;

        let stderr = match stderr_handle {
            Some(handle) => handle.await.unwrap_or_default(),
            None => String::new(),
        };

        if !status.success() {
            return Err(VdError::Process {
                program: "ffmpeg".into(),
                message: tail_lines(&stderr, 6),
            });
        }

        Ok(())
    }
}

fn path_arg(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

/// 只保留错误输出的末尾几行，避免把整屏日志塞进界面。
fn tail_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(count);
    lines[start..].join(" | ")
}
