use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

use crate::engine::ProgressFn;
use crate::{Result, VdError};

/// 协作式取消标记。
#[derive(Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// 已取消则返回错误，供长循环里轮询。
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(VdError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// 默认并发线程数。
pub const DEFAULT_THREADS: usize = 4;
/// 允许的最大并发线程数。
pub const MAX_THREADS: usize = 16;
/// 单个分段的最小字节数，低于它就不值得再切分。
const MIN_SEGMENT_BYTES: u64 = 2 * 1024 * 1024;
/// 单个分段的重试次数（非超时错误）。
const SEGMENT_RETRIES: usize = 3;
/// 超时后的重试次数：重试这么多次仍然超时就停下。
pub const TIMEOUT_RETRIES: usize = 6;
/// 分段写入的缓冲大小，攒够再落盘。
const WRITE_BUFFER: usize = 256 * 1024;

/// 重试前的等待时间，逐次拉长并封顶。
fn backoff(attempt: usize) -> std::time::Duration {
    let millis = (300 * attempt as u64).min(2000);
    std::time::Duration::from_millis(millis)
}

/// 把 `url` 下载到 `dest`，单线程，支持断点续传与失败重试。
///
/// 实际写入 `dest.part`，完成后原子改名，避免留下半截文件。
pub async fn download_file(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    dest: &Path,
    cancel: &CancelToken,
    on_progress: ProgressFn,
) -> Result<u64> {
    download_file_with(client, url, headers, dest, cancel, on_progress, 1).await
}

/// 同 [`download_file`]，但可以指定并发线程数。
///
/// `threads > 1` 且服务器支持 Range、文件足够大时，会切成多段并发下载；
/// 进度记录在 `dest.part.meta` 里，中断后再次调用会接着下。
pub async fn download_file_with(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    dest: &Path,
    cancel: &CancelToken,
    on_progress: ProgressFn,
    threads: usize,
) -> Result<u64> {
    let file_name = dest
        .file_name()
        .ok_or_else(|| VdError::other("输出路径缺少文件名"))?
        .to_string_lossy()
        .to_string();
    let part = dest.with_file_name(format!("{file_name}.part"));
    let meta = meta_path(&part);

    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let threads = threads.clamp(1, MAX_THREADS);

    if threads > 1 {
        match probe_range_with_retry(client, url, headers).await {
            Ok(Some(info)) if info.total >= MIN_SEGMENT_BYTES * 2 => {
                match download_segmented(
                    client, url, headers, &part, &meta, &info, threads, cancel, &on_progress,
                )
                .await
                {
                    Ok(bytes) => {
                        finish(&part, &meta, dest).await?;
                        return Ok(bytes);
                    }
                    Err(SegmentFailure::Cancelled) => return Err(VdError::Cancelled),
                    // 分段已按 TIMEOUT_RETRIES 重试过仍然超时：停下并保留进度。
                    Err(SegmentFailure::Timeout(message)) => {
                        return Err(VdError::Timeout(message));
                    }
                    Err(SegmentFailure::Unsupported(message)) => {
                        tracing::warn!("多线程下载不可用（{message}），回退到单线程");
                        reset(&part, &meta).await;
                    }
                    Err(SegmentFailure::Failed(message)) => {
                        // 已经下了一部分就绝不推倒重来：保留进度并报错，下次重新下载会自动续传。
                        let has_progress = load_meta(&meta)
                            .await
                            .map(|m| m.segments.iter().any(|s| s.downloaded > 0))
                            .unwrap_or(false);
                        if has_progress {
                            return Err(VdError::other(format!(
                                "下载中断：{message}（已下载的进度已保留，重新下载会自动续传）"
                            )));
                        }
                        tracing::warn!("多线程下载失败（{message}），回退到单线程");
                        reset(&part, &meta).await;
                    }
                }
            }
            Ok(_) => tracing::debug!("服务器不支持 Range 或文件太小，使用单线程下载"),
            Err(err) if err.is_timeout() => return Err(err),
            Err(err) => tracing::debug!("探测 Range 失败（{err}），使用单线程下载"),
        }
    }

    // 非超时错误最多试 3 次；超时单独计数，重试 TIMEOUT_RETRIES 次后停下。
    let mut failures = 0usize;
    let mut timeout_retries = 0usize;

    loop {
        cancel.check()?;
        let waited = failures + timeout_retries;
        if waited > 0 {
            // 退避后重试，续传会接着上次的分片继续。
            tokio::time::sleep(backoff(waited)).await;
        }

        match download_once(client, url, headers, &part, &meta, cancel, &on_progress).await {
            Ok(Some(bytes)) => {
                finish(&part, &meta, dest).await?;
                return Ok(bytes);
            }
            // 服务器不认 Range（416）或地址变了，删掉分片从头再来。
            Ok(None) => {
                reset(&part, &meta).await;
                failures += 1;
                if failures >= 3 {
                    return Err(VdError::other("服务器不支持断点续传，多次重试仍然失败"));
                }
            }
            // 取消时保留 .part，下次可以续传。
            Err(VdError::Cancelled) => return Err(VdError::Cancelled),
            Err(err) if err.is_timeout() => {
                timeout_retries += 1;
                if timeout_retries > TIMEOUT_RETRIES {
                    return Err(err);
                }
                tracing::warn!("下载超时，第 {timeout_retries}/{TIMEOUT_RETRIES} 次重试");
            }
            Err(err) => {
                failures += 1;
                if failures >= 3 {
                    return Err(err);
                }
            }
        }
    }
}

/// 下载完成：原子改名并清掉进度元数据。
async fn finish(part: &Path, meta: &Path, dest: &Path) -> Result<()> {
    tokio::fs::rename(part, dest).await?;
    let _ = tokio::fs::remove_file(meta).await;
    Ok(())
}

/// 丢弃未完成的分片与元数据。
async fn reset(part: &Path, meta: &Path) {
    let _ = tokio::fs::remove_file(part).await;
    let _ = tokio::fs::remove_file(meta).await;
}

fn meta_path(part: &Path) -> PathBuf {
    let mut name = part.as_os_str().to_owned();
    name.push(".meta");
    PathBuf::from(name)
}

/// 单个分段的进度。`end` 为闭区间上界。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SegmentState {
    start: u64,
    end: u64,
    downloaded: u64,
}

impl SegmentState {
    fn len(&self) -> u64 {
        self.end - self.start + 1
    }

    fn is_done(&self) -> bool {
        self.downloaded >= self.len()
    }
}

/// 未完成下载的进度元数据，用于跨进程续传。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PartMeta {
    url: String,
    total: u64,
    etag: Option<String>,
    /// 分段列表；单线程下载时为空。
    segments: Vec<SegmentState>,
}

async fn load_meta(path: &Path) -> Option<PartMeta> {
    let data = tokio::fs::read(path).await.ok()?;
    serde_json::from_slice(&data).ok()
}

async fn save_meta(path: &Path, meta: &PartMeta) -> Result<()> {
    let data = serde_json::to_vec(meta)
        .map_err(|e| VdError::other(format!("序列化下载进度失败：{e}")))?;
    // 先写临时文件再改名，避免写到一半被杀掉时留下损坏的进度。
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    tokio::fs::write(&tmp, data).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

/// 把总长度切成若干段，每段不小于 `MIN_SEGMENT_BYTES`（除非只有一段）。
fn plan_segments(total: u64, threads: usize) -> Vec<SegmentState> {
    let max_by_size = (total / MIN_SEGMENT_BYTES).max(1) as usize;
    let count = threads.clamp(1, max_by_size).max(1);
    let base = total / count as u64;

    let mut segments = Vec::with_capacity(count);
    let mut start = 0u64;
    for index in 0..count {
        let end = if index + 1 == count {
            total - 1
        } else {
            start + base - 1
        };
        segments.push(SegmentState {
            start,
            end,
            downloaded: 0,
        });
        start = end + 1;
    }
    segments
}

/// 解析 `Content-Range: bytes 0-0/12345` 里的总长度。
fn parse_content_range_total(value: &str) -> Option<u64> {
    let total = value.rsplit('/').next()?.trim();
    if total == "*" {
        return None;
    }
    total.parse().ok()
}

/// 解析 `Content-Range: bytes 100-199/12345` 里的起止位置。
fn parse_content_range(value: &str) -> Option<(u64, u64)> {
    let spec = value.trim().strip_prefix("bytes")?.trim();
    let (range, _total) = spec.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((start.trim().parse().ok()?, end.trim().parse().ok()?))
}

fn header_string(response: &reqwest::Response, name: reqwest::header::HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// 服务器对 Range 的支持情况。
struct RangeInfo {
    total: u64,
    etag: Option<String>,
}

/// 用 `Range: bytes=0-0` 探测总长度与 ETag。
/// 探测 Range；超时按 [`TIMEOUT_RETRIES`] 重试，仍然超时才返回超时错误。
async fn probe_range_with_retry(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
) -> Result<Option<RangeInfo>> {
    let mut timeout_retries = 0usize;
    loop {
        match probe_range(client, url, headers).await {
            Ok(info) => return Ok(info),
            Err(err) if err.is_timeout() => {
                timeout_retries += 1;
                if timeout_retries > TIMEOUT_RETRIES {
                    return Err(err);
                }
                tracing::warn!("探测超时，第 {timeout_retries}/{TIMEOUT_RETRIES} 次重试");
                tokio::time::sleep(backoff(timeout_retries)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn probe_range(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
) -> Result<Option<RangeInfo>> {
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    request = request.header(reqwest::header::RANGE, "bytes=0-0");

    let response = request.send().await.map_err(VdError::from_reqwest)?;
    if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Ok(None);
    }

    let total = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_content_range_total);
    let etag = header_string(&response, reqwest::header::ETAG);

    match total {
        Some(total) if total > 0 => Ok(Some(RangeInfo { total, etag })),
        _ => Ok(None),
    }
}

/// 分段下载的失败原因。
enum SegmentFailure {
    Cancelled,
    /// 连接或读取超时，按要求直接停下。
    Timeout(String),
    /// 服务器实际不支持分段，需要回退到单线程。
    Unsupported(String),
    Failed(String),
}

fn segment_reqwest_error(err: reqwest::Error) -> SegmentFailure {
    if err.is_timeout() {
        SegmentFailure::Timeout(err.to_string())
    } else {
        SegmentFailure::Failed(err.to_string())
    }
}

/// 记录各分段进度并负责落盘，供中断后续传。
struct SegmentTracker {
    path: PathBuf,
    url: String,
    total: u64,
    etag: Option<String>,
    state: Mutex<Vec<SegmentState>>,
    persist_lock: AsyncMutex<()>,
}

impl SegmentTracker {
    fn new(path: PathBuf, meta: &PartMeta) -> Self {
        Self {
            path,
            url: meta.url.clone(),
            total: meta.total,
            etag: meta.etag.clone(),
            state: Mutex::new(meta.segments.clone()),
            persist_lock: AsyncMutex::new(()),
        }
    }

    fn update(&self, index: usize, downloaded: u64) {
        if let Ok(mut state) = self.state.lock()
            && let Some(segment) = state.get_mut(index)
        {
            segment.downloaded = downloaded.min(segment.len());
        }
    }

    async fn persist(&self) -> Result<()> {
        let _guard = self.persist_lock.lock().await;
        let segments = match self.state.lock() {
            Ok(state) => state.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        let meta = PartMeta {
            url: self.url.clone(),
            total: self.total,
            etag: self.etag.clone(),
            segments,
        };
        save_meta(&self.path, &meta).await
    }
}

/// 分段并发下载。失败时保留 `.part` 与 `.part.meta`，下次调用会续传。
#[allow(clippy::too_many_arguments)]
async fn download_segmented(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    part: &Path,
    meta_path: &Path,
    info: &RangeInfo,
    threads: usize,
    cancel: &CancelToken,
    on_progress: &ProgressFn,
) -> std::result::Result<u64, SegmentFailure> {
    let total = info.total;
    let existing_len = tokio::fs::metadata(part).await.map(|m| m.len()).unwrap_or(0);

    // 续传只要求总长度一致；内容是否变化交给服务器裁决：
    // 每个分段请求都会带上下载时的 ETag（If-Range），一旦内容变了，
    // 服务器会返回 200 完整内容，我们据此放弃续传。
    let mut meta = load_meta(meta_path)
        .await
        .filter(|m| m.total == total && !m.segments.is_empty());

    if meta.is_none() || existing_len != total {
        let _ = tokio::fs::remove_file(meta_path).await;
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part)
            .await
            .map_err(|e| SegmentFailure::Failed(format!("创建分片文件失败：{e}")))?;
        file.set_len(total)
            .await
            .map_err(|e| SegmentFailure::Failed(format!("预分配文件失败：{e}")))?;
        drop(file);

        let fresh = PartMeta {
            url: url.to_string(),
            total,
            etag: info.etag.clone(),
            segments: plan_segments(total, threads),
        };
        save_meta(meta_path, &fresh)
            .await
            .map_err(|e| SegmentFailure::Failed(format!("写入下载进度失败：{e}")))?;
        meta = Some(fresh);
    }

    let meta = meta.expect("元数据已初始化");
    let done: u64 = meta.segments.iter().map(|s| s.downloaded.min(s.len())).sum();
    tracing::info!(
        "多线程下载：{threads} 线程 / {} 段 / 总大小 {} 字节，已完成 {} 字节",
        meta.segments.len(),
        total,
        done
    );
    let downloaded = Arc::new(AtomicU64::new(done));
    on_progress(done, Some(total));

    let tracker = Arc::new(SegmentTracker::new(meta_path.to_path_buf(), &meta));
    let semaphore = Arc::new(Semaphore::new(threads));

    // 定时落盘进度：进程被强杀时最多丢掉一秒左右的进度。
    let flusher = {
        let tracker = Arc::clone(&tracker);
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(1000));
            loop {
                ticker.tick().await;
                if cancel.is_cancelled() {
                    break;
                }
                if let Err(err) = tracker.persist().await {
                    tracing::debug!("保存下载进度失败：{err}");
                }
            }
        })
    };

    let mut tasks = Vec::new();

    for (index, segment) in meta.segments.iter().enumerate() {
        if segment.is_done() {
            continue;
        }
        let context = SegmentContext {
            client: client.clone(),
            url: url.to_string(),
            headers: headers.to_vec(),
            part: part.to_path_buf(),
            index,
            segment: segment.clone(),
            total,
            // 用元数据里记录的 ETag：它才是已下载那部分数据的版本标识。
            etag: meta.etag.clone(),
            downloaded: Arc::clone(&downloaded),
            tracker: Arc::clone(&tracker),
            on_progress: Arc::clone(on_progress),
            cancel: cancel.clone(),
            semaphore: Arc::clone(&semaphore),
        };
        tasks.push(tokio::spawn(async move { run_segment(context).await }));
    }

    let mut failure: Option<SegmentFailure> = None;
    for task in tasks {
        // 已经确定失败就不再等其余分段，直接中止，进度已落盘的部分会保留。
        if failure.is_some() {
            task.abort();
            continue;
        }
        let result = match task.await {
            Ok(result) => result,
            Err(err) => Err(SegmentFailure::Failed(format!("分段任务异常：{err}"))),
        };
        if let Err(err) = result {
            failure.get_or_insert(err);
        }
    }

    flusher.abort();

    // 无论成败都落盘进度。
    if let Err(err) = tracker.persist().await {
        tracing::warn!("保存下载进度失败：{err}");
    }

    match failure {
        Some(failure) => Err(failure),
        None => Ok(total),
    }
}

/// 单个分段下载所需的上下文。
struct SegmentContext {
    client: reqwest::Client,
    url: String,
    headers: Vec<(String, String)>,
    part: PathBuf,
    index: usize,
    segment: SegmentState,
    total: u64,
    etag: Option<String>,
    downloaded: Arc<AtomicU64>,
    tracker: Arc<SegmentTracker>,
    on_progress: ProgressFn,
    cancel: CancelToken,
    semaphore: Arc<Semaphore>,
}

async fn run_segment(context: SegmentContext) -> std::result::Result<(), SegmentFailure> {
    let _permit = match context.semaphore.acquire().await {
        Ok(permit) => permit,
        Err(_) => return Err(SegmentFailure::Failed("并发控制已关闭".into())),
    };

    let mut downloaded = context.segment.downloaded.min(context.segment.len());
    let mut last_error = String::new();
    // 非超时错误最多试 SEGMENT_RETRIES 次；超时重试 TIMEOUT_RETRIES 次后停下。
    let mut failures = 0usize;
    let mut timeout_retries = 0usize;

    loop {
        if context.cancel.is_cancelled() {
            context.tracker.update(context.index, downloaded);
            return Err(SegmentFailure::Cancelled);
        }
        let waited = failures + timeout_retries;
        if waited > 0 {
            tokio::time::sleep(backoff(waited)).await;
        }

        let from = context.segment.start + downloaded;
        if from > context.segment.end {
            break;
        }

        match fetch_segment(&context, from, &mut downloaded).await {
            Ok(()) => {
                context
                    .tracker
                    .update(context.index, context.segment.len());
                return Ok(());
            }
            Err(failure) => {
                context.tracker.update(context.index, downloaded);
                match failure {
                    // 取消与「服务器不支持分段」不重试。
                    SegmentFailure::Cancelled | SegmentFailure::Unsupported(_) => {
                        return Err(failure);
                    }
                    SegmentFailure::Timeout(message) => {
                        timeout_retries += 1;
                        last_error = message;
                        if timeout_retries > TIMEOUT_RETRIES {
                            return Err(SegmentFailure::Timeout(last_error));
                        }
                        tracing::warn!(
                            "分段 {} 超时，第 {timeout_retries}/{TIMEOUT_RETRIES} 次重试",
                            context.index
                        );
                    }
                    SegmentFailure::Failed(message) => {
                        failures += 1;
                        last_error = message;
                        if failures >= SEGMENT_RETRIES {
                            break;
                        }
                    }
                }
            }
        }
    }

    if downloaded >= context.segment.len() {
        context.tracker.update(context.index, downloaded);
        return Ok(());
    }
    Err(SegmentFailure::Failed(format!(
        "分段 {} 下载失败：{last_error}",
        context.index
    )))
}

/// 拉取一个分段的剩余部分，边写边更新进度。
async fn fetch_segment(
    context: &SegmentContext,
    from: u64,
    downloaded: &mut u64,
) -> std::result::Result<(), SegmentFailure> {
    let mut request = context.client.get(&context.url);
    for (name, value) in &context.headers {
        request = request.header(name.as_str(), value.as_str());
    }
    request = request.header(
        reqwest::header::RANGE,
        format!("bytes={}-{}", from, context.segment.end),
    );
    // 内容变了就让它返回完整内容，由调用方判定为不可用。
    if let Some(etag) = &context.etag {
        request = request.header(reqwest::header::IF_RANGE, etag);
    }

    let response = request.send().await.map_err(segment_reqwest_error)?;
    let status = response.status();

    if status == reqwest::StatusCode::OK {
        return Err(SegmentFailure::Unsupported(
            "服务器忽略了 Range 请求".to_string(),
        ));
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(SegmentFailure::Failed(format!(
            "HTTP {} {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        )));
    }

    // 必须核对服务器实际返回的范围：有的 CDN 会忽略起始位置，
    // 不校验就会把数据写到错误的偏移上，导致文件损坏。
    let returned = response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_content_range);
    match returned {
        Some((start, end)) if start == from && end == context.segment.end => {}
        Some((start, end)) => {
            return Err(SegmentFailure::Unsupported(format!(
                "服务器返回的范围 {start}-{end} 与请求的 {from}-{} 不符",
                context.segment.end
            )));
        }
        None => {
            return Err(SegmentFailure::Unsupported(
                "服务器未返回 Content-Range".to_string(),
            ));
        }
    }

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&context.part)
        .await
        .map_err(|e| SegmentFailure::Failed(format!("打开分片文件失败：{e}")))?;
    file.seek(std::io::SeekFrom::Start(from))
        .await
        .map_err(|e| SegmentFailure::Failed(format!("定位分段失败：{e}")))?;

    let mut remaining = context.segment.end - from + 1;
    let mut stream = response.bytes_stream();
    let mut outcome: std::result::Result<(), SegmentFailure> = Ok(());
    // 攒够一块再落盘，减少小写入带来的系统调用与线程切换开销。
    let mut buffer: Vec<u8> = Vec::with_capacity(WRITE_BUFFER);

    while let Some(chunk) = stream.next().await {
        if context.cancel.is_cancelled() {
            outcome = Err(SegmentFailure::Cancelled);
            break;
        }
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(err) => {
                outcome = Err(segment_reqwest_error(err));
                break;
            }
        };

        let take = (chunk.len() as u64).min(remaining) as usize;
        if take == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..take]);
        remaining -= take as u64;

        if buffer.len() < WRITE_BUFFER && remaining > 0 {
            continue;
        }
        if let Err(err) = file.write_all(&buffer).await {
            outcome = Err(SegmentFailure::Failed(format!("写入失败：{err}")));
            break;
        }

        // 只有真正写进文件才计入进度，保证元数据与磁盘一致。
        *downloaded += buffer.len() as u64;
        context.tracker.update(context.index, *downloaded);
        let total_done =
            context.downloaded.fetch_add(buffer.len() as u64, Ordering::Relaxed) + buffer.len() as u64;
        (context.on_progress)(total_done, Some(context.total));
        buffer.clear();

        if remaining == 0 {
            break;
        }
    }

    // 无论成败都刷盘，保证下次能接着下。
    let _ = file.flush().await;

    outcome?;
    if remaining > 0 {
        return Err(SegmentFailure::Failed("分段数据不完整".to_string()));
    }
    Ok(())
}

/// 单次单线程下载尝试。返回 `Ok(None)` 表示需要放弃续传重新开始。
async fn download_once(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    part: &Path,
    meta_path: &Path,
    cancel: &CancelToken,
    on_progress: &ProgressFn,
) -> Result<Option<u64>> {
    let existing = tokio::fs::metadata(part).await.map(|m| m.len()).unwrap_or(0);
    let meta = load_meta(meta_path).await;

    // 有 ETag 时交给 If-Range 判定内容是否变化；
    // 没有 ETag 又换了地址（播放地址常带一次性签名）就只能重来。
    if existing > 0 {
        let usable = match meta.as_ref() {
            Some(m) => m.etag.is_some() || m.url == url,
            None => false,
        };
        if !usable {
            return Ok(None);
        }
    }

    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    if existing > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={existing}-"));
        // 内容变了就返回完整内容，此时按重新下载处理。
        if let Some(etag) = meta.as_ref().and_then(|m| m.etag.clone()) {
            request = request.header(reqwest::header::IF_RANGE, etag);
        }
    }

    let response = request.send().await.map_err(VdError::from_reqwest)?;
    let status = response.status();

    if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(VdError::other(format!(
            "下载失败：HTTP {} {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        )));
    }

    let resume = status == reqwest::StatusCode::PARTIAL_CONTENT && existing > 0;
    if resume {
        // 核对续传起点，服务器返回别的范围就放弃续传重新下。
        let returned = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_range);
        match returned {
            Some((start, _)) if start == existing => {}
            _ => return Ok(None),
        }
    }
    let total = response.content_length().map(|len| {
        if resume {
            len + existing
        } else {
            len
        }
    });

    if !resume {
        let etag = header_string(&response, reqwest::header::ETAG);
        let _ = save_meta(
            meta_path,
            &PartMeta {
                url: url.to_string(),
                total: total.unwrap_or(0),
                etag,
                segments: Vec::new(),
            },
        )
        .await;
    }

    let mut file = if resume {
        tokio::fs::OpenOptions::new().append(true).open(part).await?
    } else {
        tokio::fs::File::create(part).await?
    };

    let mut downloaded = if resume { existing } else { 0 };
    on_progress(downloaded, total);

    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        cancel.check()?;
        let chunk = chunk.map_err(VdError::from_reqwest)?;
        file.write_all(&chunk).await?;
        downloaded += chunk.len() as u64;
        on_progress(downloaded, total);
    }

    file.flush().await?;
    drop(file);

    Ok(Some(downloaded))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const TOTAL: usize = 6 * 1024 * 1024;

    fn body() -> Arc<Vec<u8>> {
        Arc::new((0..TOTAL).map(|i| (i % 251) as u8).collect())
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("vd-dl-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn parse_range(value: Option<&str>, total: u64) -> Option<(u64, u64)> {
        let spec = value?.trim().strip_prefix("bytes=")?;
        let (start, end) = spec.split_once('-')?;
        let start: u64 = start.trim().parse().ok()?;
        let end = if end.trim().is_empty() {
            total - 1
        } else {
            end.trim().parse().ok()?
        };
        Some((start, end.min(total - 1)))
    }

    /// 起一个支持 Range 的最小 HTTP 服务器，记录收到的每个 Range 请求头。
    async fn spawn_server(
        body: Arc<Vec<u8>>,
        requests: Arc<Mutex<Vec<String>>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let body = Arc::clone(&body);
                let requests = Arc::clone(&requests);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut read = 0usize;
                    loop {
                        let Ok(n) = socket.read(&mut buf[read..]).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        read += n;
                        if buf[..read].windows(4).any(|w| w == b"\r\n\r\n") || read == buf.len() {
                            break;
                        }
                    }

                    let head = String::from_utf8_lossy(&buf[..read]).to_string();
                    let range = head
                        .lines()
                        .find(|line| line.to_ascii_lowercase().starts_with("range:"))
                        .map(|line| line[6..].trim().to_string());
                    let if_range = head
                        .lines()
                        .find(|line| line.to_ascii_lowercase().starts_with("if-range:"))
                        .map(|line| line[9..].trim().to_string());
                    requests
                        .lock()
                        .unwrap()
                        .push(range.clone().unwrap_or_default());

                    let total = body.len() as u64;
                    // 内容变了（If-Range 不匹配）就返回完整内容。
                    let stale = if_range.map(|value| value != "\"v1\"").unwrap_or(false);
                    match parse_range(range.as_deref(), total) {
                        Some((start, end)) if !stale => {
                            let slice = &body[start as usize..=end as usize];
                            let header = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: \"v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                slice.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(slice).await;
                        }
                        _ => {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nETag: \"v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&body).await;
                        }
                    }
                    let _ = socket.flush().await;
                });
            }
        });
        (format!("http://{addr}/video.mp4"), handle)
    }

    fn no_progress() -> ProgressFn {
        Arc::new(|_downloaded, _total| {})
    }

    #[test]
    fn plan_segments_covers_whole_file_without_overlap() {
        let total = 10 * 1024 * 1024u64;
        let segments = plan_segments(total, 4);
        assert_eq!(segments.len(), 4);

        let mut cursor = 0u64;
        for segment in &segments {
            assert_eq!(segment.start, cursor, "分段必须首尾相接");
            assert!(segment.end >= segment.start);
            cursor = segment.end + 1;
        }
        assert_eq!(cursor, total, "最后一个分段必须覆盖到文件末尾");
        assert_eq!(segments.iter().map(SegmentState::len).sum::<u64>(), total);
    }

    #[test]
    fn plan_segments_limits_count_by_min_size() {
        // 6 MiB / 2 MiB = 最多 3 段，即使要了 8 线程。
        let segments = plan_segments(6 * 1024 * 1024, 8);
        assert_eq!(segments.len(), 3);

        // 小文件只切一段。
        assert_eq!(plan_segments(1024, 8).len(), 1);
    }

    #[test]
    fn parses_content_range_total() {
        assert_eq!(parse_content_range_total("bytes 0-0/12345"), Some(12345));
        assert_eq!(parse_content_range_total("bytes 10-20/*"), None);
        assert_eq!(parse_content_range_total("bogus"), None);
    }

    #[test]
    fn parses_content_range_bounds() {
        assert_eq!(parse_content_range("bytes 100-199/12345"), Some((100, 199)));
        assert_eq!(parse_content_range("bytes 0-0/1"), Some((0, 0)));
        assert_eq!(parse_content_range("bogus"), None);
    }

    #[tokio::test]
    async fn meta_roundtrip() {
        let dir = temp_dir("meta");
        let path = dir.join("video.mp4.part.meta");
        let meta = PartMeta {
            url: "https://example.com/v".into(),
            total: 100,
            etag: Some("\"v1\"".into()),
            segments: vec![SegmentState {
                start: 0,
                end: 99,
                downloaded: 42,
            }],
        };
        save_meta(&path, &meta).await.unwrap();
        let loaded = load_meta(&path).await.unwrap();
        assert_eq!(loaded.url, meta.url);
        assert_eq!(loaded.total, 100);
        assert_eq!(loaded.segments[0].downloaded, 42);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn segmented_download_matches_source() {
        let body = body();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (url, server) = spawn_server(Arc::clone(&body), Arc::clone(&requests)).await;

        let dir = temp_dir("parallel");
        let dest = dir.join("video.mp4");
        let client = reqwest::Client::new();
        let cancel = CancelToken::new();

        let bytes = download_file_with(&client, &url, &[], &dest, &cancel, no_progress(), 4)
            .await
            .unwrap();

        assert_eq!(bytes, TOTAL as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), *body, "并发下载内容必须与源一致");

        let ranges = requests.lock().unwrap().clone();
        // 一次探测 + 每个分段各一次。
        assert!(ranges.iter().any(|r| r == "bytes=0-0"), "应先探测 Range");
        assert!(ranges.len() >= 4, "应并发请求多个分段，实际：{ranges:?}");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn single_thread_download_matches_source() {
        let body = body();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (url, server) = spawn_server(Arc::clone(&body), Arc::clone(&requests)).await;

        let dir = temp_dir("single");
        let dest = dir.join("video.mp4");
        let client = reqwest::Client::new();
        let cancel = CancelToken::new();

        let bytes = download_file(&client, &url, &[], &dest, &cancel, no_progress())
            .await
            .unwrap();

        assert_eq!(bytes, TOTAL as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), *body);
        // 单线程不应发 Range 请求。
        assert!(requests.lock().unwrap().iter().all(|r| r.is_empty()));

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resumes_without_refetching_finished_segments() {
        let body = body();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (url, server) = spawn_server(Arc::clone(&body), Arc::clone(&requests)).await;

        let dir = temp_dir("resume");
        let dest = dir.join("video.mp4");
        let part = dest.with_file_name("video.mp4.part");
        let meta_file = meta_path(&part);

        let total = TOTAL as u64;
        let segments = plan_segments(total, 4);
        let mut meta = PartMeta {
            url: url.clone(),
            total,
            etag: Some("\"v1\"".into()),
            segments: segments.clone(),
        };
        // 第 0 段已完成，第 1 段下了一半。
        meta.segments[0].downloaded = meta.segments[0].len();
        let half = meta.segments[1].len() / 2;
        meta.segments[1].downloaded = half;

        {
            let mut file = std::fs::File::create(&part).unwrap();
            file.set_len(total).unwrap();

            let first = &segments[0];
            file.seek(SeekFrom::Start(first.start)).unwrap();
            file.write_all(&body[first.start as usize..=first.end as usize])
                .unwrap();

            let second = &segments[1];
            file.seek(SeekFrom::Start(second.start)).unwrap();
            file.write_all(&body[second.start as usize..(second.start + half) as usize])
                .unwrap();
            file.flush().unwrap();
        }
        save_meta(&meta_file, &meta).await.unwrap();

        let client = reqwest::Client::new();
        let cancel = CancelToken::new();
        let bytes = download_file_with(&client, &url, &[], &dest, &cancel, no_progress(), 4)
            .await
            .unwrap();

        assert_eq!(bytes, total);
        assert_eq!(std::fs::read(&dest).unwrap(), *body, "续传后内容必须完整正确");

        let ranges = requests.lock().unwrap().clone();
        let first = &segments[0];
        let second = &segments[1];
        assert!(
            !ranges.contains(&format!("bytes={}-{}", first.start, first.end)),
            "已完成的分段不应重新请求：{ranges:?}"
        );
        assert!(
            ranges.contains(&format!(
                "bytes={}-{}",
                second.start + half,
                second.end
            )),
            "未完成的分段应从断点继续：{ranges:?}"
        );
        assert!(!meta_file.exists(), "完成后应清理进度元数据");
        assert!(!part.exists(), "完成后应改名，不留 .part");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 超时重试 6 次后停下：共 7 次请求（1 次首试 + 6 次重试）。
    #[tokio::test]
    async fn retries_timeout_six_times_then_stops() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(0usize));
        let counter = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let counter = Arc::clone(&counter);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    if socket.read(&mut buf).await.is_ok() {
                        *counter.lock().unwrap() += 1;
                    }
                    // 故意不响应，等客户端超时。
                    tokio::time::sleep(Duration::from_secs(30)).await;
                });
            }
        });

        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(1))
            .read_timeout(Duration::from_millis(200))
            .build()
            .unwrap();

        let dir = temp_dir("timeout");
        let dest = dir.join("video.mp4");
        let cancel = CancelToken::new();
        let started = std::time::Instant::now();

        let err = download_file_with(
            &client,
            &format!("http://{addr}/v.mp4"),
            &[],
            &dest,
            &cancel,
            no_progress(),
            4,
        )
        .await
        .unwrap_err();

        assert!(err.is_timeout(), "超时应在重试后停下，实际：{err}");
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "重试不应无限进行，耗时 {:?}",
            started.elapsed()
        );
        assert_eq!(
            *requests.lock().unwrap(),
            1 + TIMEOUT_RETRIES,
            "应为首试 1 次 + 重试 {TIMEOUT_RETRIES} 次"
        );

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn restart_when_etag_changes() {
        let body = body();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (url, server) = spawn_server(Arc::clone(&body), Arc::clone(&requests)).await;

        let dir = temp_dir("etagchange");
        let dest = dir.join("video.mp4");
        let part = dest.with_file_name("video.mp4.part");
        let meta_file = meta_path(&part);

        // 伪造一个内容已经变了的进度（ETag 与服务器不一致）。
        let total = TOTAL as u64;
        let segments = plan_segments(total, 4);
        {
            let file = std::fs::File::create(&part).unwrap();
            file.set_len(total).unwrap();
        }
        save_meta(
            &meta_file,
            &PartMeta {
                url: url.clone(),
                total,
                etag: Some("\"old\"".into()),
                segments,
            },
        )
        .await
        .unwrap();

        let client = reqwest::Client::new();
        let cancel = CancelToken::new();
        let bytes = download_file_with(&client, &url, &[], &dest, &cancel, no_progress(), 4)
            .await
            .unwrap();

        assert_eq!(bytes, total);
        assert_eq!(std::fs::read(&dest).unwrap(), *body, "内容变了必须整体重下");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
