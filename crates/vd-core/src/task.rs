use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::mpsc::UnboundedSender;

use crate::download::CancelToken;
use crate::engine::{Downloader, ProgressFn};
use crate::media::{Ffmpeg, FractionFn};
use crate::model::{
    sanitize_filename, AudioOutput, Container, DownloadOptions, MediaFormat, MediaInfo, Selection,
    StreamKind,
};
use crate::{paths, Result, VdError};

/// 任务所处阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stage {
    #[default]
    Preparing,
    Downloading,
    Merging,
    Converting,
    Done,
    Failed,
    Cancelled,
}

impl Stage {
    pub fn label(&self) -> &'static str {
        match self {
            Stage::Preparing => "准备中",
            Stage::Downloading => "下载中",
            Stage::Merging => "合成中",
            Stage::Converting => "转封装中",
            Stage::Done => "已完成",
            Stage::Failed => "失败",
            Stage::Cancelled => "已取消",
        }
    }
}

/// 任务进度快照。
#[derive(Debug, Clone, Default)]
pub struct TaskProgress {
    pub stage: Stage,
    pub message: String,
    pub downloaded: u64,
    pub total: Option<u64>,
    /// 字节每秒。
    pub speed_bps: f64,
    pub eta_secs: Option<f64>,
    /// 整体进度 0.0~1.0；总大小未知时为 None。
    pub fraction: Option<f64>,
}

/// 任务事件，流向界面。
#[derive(Debug, Clone)]
pub enum TaskEvent {
    Progress { id: u64, progress: TaskProgress },
    Finished { id: u64, outputs: Vec<PathBuf> },
    Failed { id: u64, error: String },
    Cancelled { id: u64 },
}

/// 一次下载任务的全部输入。
pub struct TaskRequest {
    pub id: u64,
    pub info: MediaInfo,
    pub options: DownloadOptions,
    pub downloader: Arc<dyn Downloader>,
    pub ffmpeg: Ffmpeg,
    pub cancel: CancelToken,
    pub events: UnboundedSender<TaskEvent>,
}

/// 执行任务，完成后返回产出文件路径。
pub async fn run(request: TaskRequest) -> Result<Vec<PathBuf>> {
    let TaskRequest {
        id,
        info,
        options,
        downloader,
        ffmpeg,
        cancel,
        events,
    } = request;

    let reporter = Reporter::new(id, events);
    let result = execute(
        &reporter,
        &info,
        &options,
        downloader.as_ref(),
        &ffmpeg,
        &cancel,
    )
    .await;

    match &result {
        Ok(outputs) => {
            let _ = reporter.tx.send(TaskEvent::Finished {
                id,
                outputs: outputs.clone(),
            });
        }
        Err(VdError::Cancelled) => {
            let _ = reporter.tx.send(TaskEvent::Cancelled { id });
        }
        Err(err) => {
            let _ = reporter.tx.send(TaskEvent::Failed {
                id,
                error: err.to_string(),
            });
        }
    }

    result
}

async fn execute(
    reporter: &Arc<Reporter>,
    info: &MediaInfo,
    options: &DownloadOptions,
    downloader: &dyn Downloader,
    ffmpeg: &Ffmpeg,
    cancel: &CancelToken,
) -> Result<Vec<PathBuf>> {
    let output_dir = &options.output_dir;
    paths::ensure_dir(output_dir)?;

    let base = sanitize_filename(&info.title);
    let work = output_dir.join(format!(".{base}.vd-tmp"));

    // 保留历史临时目录：里面可能有未完成的 .part，同一标题再次下载时即可续传。
    cleanup_stale_work_dirs(output_dir, &work).await;
    paths::ensure_dir(&work)?;

    let result = run_pipeline(
        reporter, info, options, downloader, ffmpeg, cancel, &work, &base,
    )
    .await;

    // 只有成功才清理；失败或取消时保留，供下次续传。
    if result.is_ok() {
        let _ = tokio::fs::remove_dir_all(&work).await;
    }

    result
}

/// 临时目录保留时长上限，超过就当作陈旧文件清掉。
const WORK_DIR_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(3 * 24 * 60 * 60);

/// 清理输出目录里长期没人管的临时目录，避免无限堆积。
async fn cleanup_stale_work_dirs(output_dir: &Path, keep: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(output_dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path == keep {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with('.') || !name.ends_with(".vd-tmp") {
            continue;
        }
        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let stale = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .map(|age| age > WORK_DIR_MAX_AGE)
            .unwrap_or(false);
        if stale {
            let _ = tokio::fs::remove_dir_all(&path).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_pipeline(
    reporter: &Arc<Reporter>,
    info: &MediaInfo,
    options: &DownloadOptions,
    downloader: &dyn Downloader,
    ffmpeg: &Ffmpeg,
    cancel: &CancelToken,
    work: &Path,
    base: &str,
) -> Result<Vec<PathBuf>> {
    let output_dir = &options.output_dir;
    let duration = info.duration;

    reporter.enter(Stage::Preparing, "准备中", 0.0, 0.02);

    match &options.selection {
        Selection::VideoAndAudio {
            video,
            audio,
            mux,
        } => {
            let vf = info.find(video).ok_or(VdError::NoFormat)?.clone();
            let af = info.find(audio).ok_or(VdError::NoFormat)?.clone();

            if vf.kind == StreamKind::Muxed || af.extract_audio_from.is_some() {
                // 选中的视频流本身已带声音（或没有独立音轨可取），直接下载视频即可。
                let out = download_video(
                    reporter, downloader, ffmpeg, cancel, &vf, work, base, output_dir,
                    options.container, duration, 0.02, 0.98,
                )
                .await?;
                return Ok(vec![out]);
            }

            if *mux {
                reporter.enter(Stage::Downloading, "下载视频流", 0.02, 0.53);
                let v = downloader
                    .fetch(&vf, work, "video", cancel, reporter.download_fn())
                    .await?;

                reporter.enter(Stage::Downloading, "下载音频流", 0.55, 0.25);
                let a = downloader
                    .fetch(&af, work, "audio", cancel, reporter.download_fn())
                    .await?;

                reporter.enter(Stage::Merging, "合成音视频", 0.80, 0.20);
                let out = unique_path(
                    output_dir,
                    &format!("{base} [{}]", quality_tag(&vf)),
                    options.container.ext(),
                );
                ffmpeg
                    .merge(
                        &v,
                        &a,
                        &out,
                        options.container,
                        duration,
                        Some(reporter.fraction_fn()),
                    )
                    .await?;
                Ok(vec![out])
            } else {
                reporter.enter(Stage::Downloading, "下载视频流", 0.02, 0.63);
                let v = downloader
                    .fetch(&vf, work, "video", cancel, reporter.download_fn())
                    .await?;
                let out_v = unique_path(
                    output_dir,
                    &format!("{base} [视频 {}]", quality_tag(&vf)),
                    &ext_of(&v),
                );
                move_file(&v, &out_v).await?;

                reporter.enter(Stage::Downloading, "下载音频流", 0.65, 0.35);
                let a = downloader
                    .fetch(&af, work, "audio", cancel, reporter.download_fn())
                    .await?;
                let out_a = unique_path(output_dir, &format!("{base} [音频]"), &ext_of(&a));
                move_file(&a, &out_a).await?;

                Ok(vec![out_v, out_a])
            }
        }

        Selection::VideoOnly { video } => {
            let vf = info.find(video).ok_or(VdError::NoFormat)?.clone();
            let out = download_video(
                reporter, downloader, ffmpeg, cancel, &vf, work, base, output_dir,
                options.container, duration, 0.02, 0.98,
            )
            .await?;
            Ok(vec![out])
        }

        Selection::AudioOnly { audio } => {
            let af = info.find(audio).ok_or(VdError::NoFormat)?.clone();

            // 没有独立音轨时，先下载视频再抽音轨。
            if let Some(source_id) = af.extract_audio_from.clone() {
                let vf = info.find(&source_id).ok_or(VdError::NoFormat)?.clone();
                reporter.enter(Stage::Downloading, "下载视频（用于提取音频）", 0.02, 0.88);
                let downloaded = downloader
                    .fetch(&vf, work, "video", cancel, reporter.download_fn())
                    .await?;

                let format = match options.audio_output {
                    AudioOutput::Keep => AudioOutput::M4a,
                    other => other,
                };
                let target_ext = match format {
                    AudioOutput::Mp3 => "mp3",
                    AudioOutput::M4a => "m4a",
                    AudioOutput::Wav => "wav",
                    AudioOutput::Keep => "m4a",
                };
                let out = unique_path(output_dir, base, target_ext);

                reporter.enter(Stage::Converting, "提取音频", 0.90, 0.10);
                ffmpeg
                    .convert_audio(
                        &downloaded,
                        &out,
                        format,
                        duration,
                        Some(reporter.fraction_fn()),
                    )
                    .await?;
                return Ok(vec![out]);
            }

            reporter.enter(Stage::Downloading, "下载音频流", 0.02, 0.88);
            let downloaded = downloader
                .fetch(&af, work, "audio", cancel, reporter.download_fn())
                .await?;

            let target_ext = match options.audio_output {
                AudioOutput::Keep => ext_of(&downloaded),
                AudioOutput::Mp3 => "mp3".to_string(),
                AudioOutput::M4a => "m4a".to_string(),
                AudioOutput::Wav => "wav".to_string(),
            };

            let out = unique_path(output_dir, base, &target_ext);

            if options.audio_output == AudioOutput::Keep {
                move_file(&downloaded, &out).await?;
            } else {
                reporter.enter(Stage::Converting, "转换音频格式", 0.90, 0.10);
                ffmpeg
                    .convert_audio(
                        &downloaded,
                        &out,
                        options.audio_output,
                        duration,
                        Some(reporter.fraction_fn()),
                    )
                    .await?;
            }
            Ok(vec![out])
        }
    }
}

/// 下载单个视频文件并按需转成目标容器。
#[allow(clippy::too_many_arguments)]
async fn download_video(
    reporter: &Arc<Reporter>,
    downloader: &dyn Downloader,
    ffmpeg: &Ffmpeg,
    cancel: &CancelToken,
    format: &MediaFormat,
    work: &Path,
    base: &str,
    output_dir: &Path,
    container: Container,
    duration: Option<f64>,
    base_fraction: f64,
    span: f64,
) -> Result<PathBuf> {
    reporter.enter(
        Stage::Downloading,
        "下载视频",
        base_fraction,
        span * 0.88,
    );
    let downloaded = downloader
        .fetch(format, work, "video", cancel, reporter.download_fn())
        .await?;

    let out = unique_path(
        output_dir,
        &format!("{base} [{}]", quality_tag(format)),
        container.ext(),
    );

    if ext_of(&downloaded).eq_ignore_ascii_case(container.ext()) {
        move_file(&downloaded, &out).await?;
    } else {
        reporter.enter(
            Stage::Converting,
            &format!("转封装为 {}", container.label()),
            base_fraction + span * 0.88,
            span * 0.12,
        );
        ffmpeg
            .remux(
                &downloaded,
                &out,
                container,
                duration,
                Some(reporter.fraction_fn()),
            )
            .await?;
    }

    Ok(out)
}

fn ext_of(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_else(|| "mp4".to_string())
}

fn quality_tag(format: &MediaFormat) -> String {
    match format.height {
        Some(height) => match format.fps {
            Some(fps) if fps >= 50.0 => format!("{height}P{:.0}", fps),
            _ => format!("{height}P"),
        },
        None => "video".to_string(),
    }
}

/// 生成不与已有文件冲突的路径：已存在时追加 (1)、(2)…
fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let mut candidate = dir.join(format!("{stem}.{ext}"));
    let mut index = 1;
    while candidate.exists() {
        candidate = dir.join(format!("{stem} ({index}).{ext}"));
        index += 1;
    }
    candidate
}

/// 移动文件；跨设备时退化为复制后删除。
async fn move_file(from: &Path, to: &Path) -> Result<()> {
    if tokio::fs::rename(from, to).await.is_ok() {
        return Ok(());
    }
    tokio::fs::copy(from, to).await?;
    tokio::fs::remove_file(from).await?;
    Ok(())
}

#[derive(Default)]
struct Inner {
    stage: Stage,
    message: String,
    downloaded: u64,
    total: Option<u64>,
    base: f64,
    span: f64,
    speed: f64,
    last_speed_at: Option<Instant>,
    last_speed_bytes: u64,
    last_emit: Option<Instant>,
}

/// 负责节流地向前端推送进度。
struct Reporter {
    id: u64,
    tx: UnboundedSender<TaskEvent>,
    inner: Mutex<Inner>,
}

impl Reporter {
    fn new(id: u64, tx: UnboundedSender<TaskEvent>) -> Arc<Self> {
        Arc::new(Self {
            id,
            tx,
            inner: Mutex::new(Inner::default()),
        })
    }

    /// 进入新阶段。`base` 与 `span` 描述该阶段占整体进度的区间。
    fn enter(&self, stage: Stage, message: impl Into<String>, base: f64, span: f64) {
        let mut inner = self.inner.lock().unwrap();
        inner.stage = stage;
        inner.message = message.into();
        inner.base = base;
        inner.span = span;
        inner.downloaded = 0;
        inner.total = None;
        inner.speed = 0.0;
        inner.last_speed_at = None;
        inner.last_speed_bytes = 0;
        self.emit(&mut inner, true);
    }

    fn download_fn(self: &Arc<Self>) -> ProgressFn {
        let reporter = Arc::clone(self);
        Arc::new(move |downloaded, total| {
            let mut inner = reporter.inner.lock().unwrap();
            inner.downloaded = downloaded;
            inner.total = total;

            let now = Instant::now();
            match inner.last_speed_at {
                None => {
                    inner.last_speed_at = Some(now);
                    inner.last_speed_bytes = downloaded;
                }
                Some(last) => {
                    let elapsed = now.duration_since(last).as_secs_f64();
                    if elapsed >= 0.4 {
                        let delta = downloaded.saturating_sub(inner.last_speed_bytes);
                        let instant = delta as f64 / elapsed;
                        inner.speed = if inner.speed > 0.0 {
                            inner.speed * 0.6 + instant * 0.4
                        } else {
                            instant
                        };
                        inner.last_speed_at = Some(now);
                        inner.last_speed_bytes = downloaded;
                    }
                }
            }

            reporter.emit(&mut inner, false);
        })
    }

    fn fraction_fn(self: &Arc<Self>) -> FractionFn {
        let reporter = Arc::clone(self);
        Arc::new(move |fraction| {
            let mut inner = reporter.inner.lock().unwrap();
            let overall = inner.base + inner.span * fraction.clamp(0.0, 1.0);
            inner.downloaded = 0;
            inner.total = None;
            inner.speed = 0.0;
            reporter.emit_fraction(&mut inner, overall, false);
        })
    }

    fn emit(&self, inner: &mut Inner, force: bool) {
        let fraction = match inner.total {
            Some(total) if total > 0 => {
                Some(inner.base + inner.span * (inner.downloaded as f64 / total as f64))
            }
            _ => None,
        };
        let eta = match (inner.total, inner.speed) {
            (Some(total), speed) if speed > 0.0 && total > inner.downloaded => {
                Some((total - inner.downloaded) as f64 / speed)
            }
            _ => None,
        };
        self.send(
            inner,
            TaskProgress {
                stage: inner.stage,
                message: inner.message.clone(),
                downloaded: inner.downloaded,
                total: inner.total,
                speed_bps: inner.speed,
                eta_secs: eta,
                fraction,
            },
            force,
        );
    }

    fn emit_fraction(&self, inner: &mut Inner, overall: f64, force: bool) {
        self.send(
            inner,
            TaskProgress {
                stage: inner.stage,
                message: inner.message.clone(),
                downloaded: 0,
                total: None,
                speed_bps: 0.0,
                eta_secs: None,
                fraction: Some(overall),
            },
            force,
        );
    }

    fn send(&self, inner: &mut Inner, progress: TaskProgress, force: bool) {
        let now = Instant::now();
        if !force
            && let Some(last) = inner.last_emit
            && now.duration_since(last) < std::time::Duration::from_millis(120)
        {
            return;
        }
        inner.last_emit = Some(now);
        let _ = self.tx.send(TaskEvent::Progress {
            id: self.id,
            progress,
        });
    }
}
