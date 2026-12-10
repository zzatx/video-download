use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// 站点标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Site {
    Bilibili,
    Douyin,
    Youtube,
    Other(String),
}

impl Site {
    /// 根据链接判断站点。
    pub fn from_url(url: &str) -> Site {
        let host = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
            .unwrap_or_default();

        if host.contains("bilibili.com") || host.contains("b23.tv") || host.contains("bilivideo") {
            Site::Bilibili
        } else if host.contains("douyin.com") || host.contains("iesdouyin.com") {
            Site::Douyin
        } else if host.contains("youtube.com") || host.contains("youtu.be") {
            Site::Youtube
        } else if host.is_empty() {
            Site::Other(String::new())
        } else {
            Site::Other(host)
        }
    }

    /// 用于存储凭据、路由引擎的稳定键。
    pub fn key(&self) -> &str {
        match self {
            Site::Bilibili => "bilibili",
            Site::Douyin => "douyin",
            Site::Youtube => "youtube",
            Site::Other(host) => host.as_str(),
        }
    }

    /// 界面展示名。
    pub fn display(&self) -> &str {
        match self {
            Site::Bilibili => "哔哩哔哩",
            Site::Douyin => "抖音",
            Site::Youtube => "YouTube",
            Site::Other(host) => host.as_str(),
        }
    }

    /// 写入 Netscape Cookie 文件时使用的域。
    pub fn cookie_domain(&self) -> &str {
        match self {
            Site::Bilibili => ".bilibili.com",
            Site::Douyin => ".douyin.com",
            Site::Youtube => ".youtube.com",
            Site::Other(host) => host.as_str(),
        }
    }
}

/// 单个流的类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamKind {
    /// 音视频已封装在一起。
    Muxed,
    /// 只有画面。
    VideoOnly,
    /// 只有声音。
    AudioOnly,
}

/// 一个可下载的流。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaFormat {
    /// 引擎内唯一的格式 ID。
    pub id: String,
    pub kind: StreamKind,
    /// 原始容器扩展名，如 mp4 / m4a / flv / webm。
    pub ext: String,
    /// 展示用标签，如 "1080P60 · H.264"。
    pub label: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f32>,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    /// 码率，单位 bps。
    pub bitrate: Option<u64>,
    /// 预计大小，单位字节。
    pub size: Option<u64>,
    /// 直链（自研引擎提供）。
    pub url: Option<String>,
    pub backup_urls: Vec<String>,
    /// 下载该流必须携带的请求头。
    pub headers: Vec<(String, String)>,
    /// 是否需要登录才能拿到该清晰度。
    pub needs_login: bool,
    /// 附加说明，如 "需大会员"。
    pub note: Option<String>,
    /// 该音频项没有独立地址，需要从指定 ID 的视频格式里提取音轨。
    pub extract_audio_from: Option<String>,
}

impl MediaFormat {
    /// 用于比较画质的排序键。
    pub fn quality_key(&self) -> (u32, u32, u64) {
        let height = self.height.unwrap_or(0);
        let fps = self.fps.map(|f| (f * 10.0) as u32).unwrap_or(0);
        let bitrate = self.bitrate.unwrap_or(0);
        (height, fps, bitrate)
    }

    /// 音轨排序键。
    pub fn audio_key(&self) -> (u64, u64) {
        (self.bitrate.unwrap_or(0), self.size.unwrap_or(0))
    }

    pub fn size_text(&self) -> String {
        match self.size {
            Some(bytes) => human_size(bytes),
            None => "大小未知".to_string(),
        }
    }

    pub fn resolution_text(&self) -> String {
        match (self.width, self.height) {
            (Some(w), Some(h)) => format!("{w}×{h}"),
            (None, Some(h)) => format!("{h}P"),
            _ => "-".to_string(),
        }
    }

    pub fn codec_text(&self) -> String {
        let v = self.vcodec.as_deref().map(short_codec).unwrap_or_default();
        let a = self.acodec.as_deref().map(short_codec).unwrap_or_default();
        match (v.is_empty(), a.is_empty()) {
            (true, true) => "-".to_string(),
            (false, true) => v,
            (true, false) => a,
            (false, false) => format!("{v} + {a}"),
        }
    }
}

fn short_codec(codec: &str) -> String {
    let lower = codec.to_ascii_lowercase();
    if lower.starts_with("avc") || lower.contains("h264") || lower.contains("x264") {
        "H.264".into()
    } else if lower.starts_with("hev") || lower.contains("h265") || lower.contains("x265") {
        "H.265".into()
    } else if lower.starts_with("av01") || lower.contains("av1") {
        "AV1".into()
    } else if lower.starts_with("vp9") || lower.starts_with("vp09") {
        "VP9".into()
    } else if lower.starts_with("mp4a") || lower.contains("aac") {
        "AAC".into()
    } else if lower.starts_with("opus") {
        "Opus".into()
    } else if lower.starts_with("mp3") || lower.contains("mpeg") && lower.contains("audio") {
        "MP3".into()
    } else if lower == "none" {
        String::new()
    } else {
        codec.to_ascii_uppercase()
    }
}

/// 解析结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaInfo {
    pub site: Site,
    pub source_url: String,
    pub title: String,
    pub author: Option<String>,
    pub cover: Option<String>,
    /// 时长，单位秒。
    pub duration: Option<f64>,
    pub formats: Vec<MediaFormat>,
    /// 产出该结果的引擎 ID。
    pub engine: String,
    /// 整体是否需要登录。
    pub requires_login: bool,
    pub warnings: Vec<String>,
}

impl MediaInfo {
    /// 所有含画面的格式（含已封装音视频的）。
    pub fn video_formats(&self) -> Vec<&MediaFormat> {
        self.formats
            .iter()
            .filter(|f| f.kind != StreamKind::AudioOnly)
            .collect()
    }

    /// 所有纯音频格式。
    pub fn audio_formats(&self) -> Vec<&MediaFormat> {
        self.formats
            .iter()
            .filter(|f| f.kind == StreamKind::AudioOnly)
            .collect()
    }

    pub fn find(&self, id: &str) -> Option<&MediaFormat> {
        self.formats.iter().find(|f| f.id == id)
    }

    /// 画质最好的视频格式。
    pub fn best_video(&self) -> Option<&MediaFormat> {
        self.video_formats().into_iter().max_by_key(|f| f.quality_key())
    }

    /// 码率最高的音频格式。
    pub fn best_audio(&self) -> Option<&MediaFormat> {
        self.audio_formats().into_iter().max_by_key(|f| f.audio_key())
    }

    /// 是否存在音视频分离的情况。
    pub fn has_split_streams(&self) -> bool {
        let has_video_only = self
            .formats
            .iter()
            .any(|f| f.kind == StreamKind::VideoOnly);
        let has_audio_only = self
            .formats
            .iter()
            .any(|f| f.kind == StreamKind::AudioOnly);
        has_video_only && has_audio_only
    }
}

/// 输出容器格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Container {
    Mp4,
    Avi,
    Mov,
}

impl Container {
    pub fn ext(&self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Avi => "avi",
            Container::Mov => "mov",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Container::Mp4 => "MP4",
            Container::Avi => "AVI",
            Container::Mov => "MOV",
        }
    }

    pub fn all() -> [Container; 3] {
        [Container::Mp4, Container::Avi, Container::Mov]
    }
}

/// 音频单独下载时的输出格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioOutput {
    /// 保持原始封装。
    Keep,
    Mp3,
    M4a,
    Wav,
}

impl AudioOutput {
    pub fn label(&self) -> &'static str {
        match self {
            AudioOutput::Keep => "原始格式",
            AudioOutput::Mp3 => "MP3",
            AudioOutput::M4a => "M4A",
            AudioOutput::Wav => "WAV",
        }
    }

    pub fn all() -> [AudioOutput; 4] {
        [
            AudioOutput::Keep,
            AudioOutput::Mp3,
            AudioOutput::M4a,
            AudioOutput::Wav,
        ]
    }
}

/// 用户选择要下载什么。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// 同时下载音频和视频。`mux` 为 true 时合成一个文件。
    VideoAndAudio {
        video: String,
        audio: String,
        mux: bool,
    },
    /// 只要画面。
    VideoOnly { video: String },
    /// 只要声音。
    AudioOnly { audio: String },
}

/// 一次下载任务的完整选项。
#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub selection: Selection,
    pub container: Container,
    pub audio_output: AudioOutput,
    pub output_dir: PathBuf,
}

/// 字节数转可读文本。
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// 速率转可读文本。
pub fn human_speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec <= 0.0 {
        return "-".to_string();
    }
    format!("{}/s", human_size(bytes_per_sec as u64))
}

/// 秒数转 时:分:秒。
pub fn human_duration(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// 把标题转成安全的文件名。
pub fn sanitize_filename(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    for ch in title.chars() {
        match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => out.push(' '),
            '\n' | '\r' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    let trimmed = out.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        "video".to_string()
    } else {
        trimmed.chars().take(120).collect()
    }
}

/// 把格式 ID 之类的短标识转成可安全嵌进文件名的片段。
pub fn safe_token(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "f".to_string()
    } else {
        cleaned
    }
}
