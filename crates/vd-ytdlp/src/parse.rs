//! 把 yt-dlp 的 `--dump-single-json` 输出转成统一的数据模型。

use serde_json::Value;

use vd_core::model::{MediaFormat, MediaInfo, Site, StreamKind};
use vd_core::{Result, VdError};

/// 解析 yt-dlp 的单视频 JSON。
pub fn parse_info(json: &Value, source_url: &str) -> Result<MediaInfo> {
    // 播放列表取第一条。
    let root = match json.get("entries").and_then(Value::as_array) {
        Some(entries) => entries
            .first()
            .ok_or_else(|| VdError::parse("播放列表为空"))?,
        None => json,
    };

    let title = root
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("未命名视频")
        .to_string();

    let author = root
        .get("uploader")
        .or_else(|| root.get("channel"))
        .or_else(|| root.get("creator"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let cover = root
        .get("thumbnail")
        .and_then(Value::as_str)
        .map(str::to_string);

    let duration = root.get("duration").and_then(Value::as_f64);

    let mut formats: Vec<MediaFormat> = root
        .get("formats")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|f| parse_format(f, duration))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    // 单文件站点可能没有 formats 数组，只有顶层 url。
    if formats.is_empty()
        && let Some(url) = root.get("url").and_then(Value::as_str)
    {
        formats.push(MediaFormat {
            id: root
                .get("format_id")
                .and_then(Value::as_str)
                .unwrap_or("default")
                .to_string(),
            kind: StreamKind::Muxed,
            ext: root
                .get("ext")
                .and_then(Value::as_str)
                .unwrap_or("mp4")
                .to_string(),
            label: "默认清晰度".into(),
            width: root.get("width").and_then(Value::as_u64).map(|v| v as u32),
            height: root.get("height").and_then(Value::as_u64).map(|v| v as u32),
            fps: root.get("fps").and_then(Value::as_f64).map(|v| v as f32),
            vcodec: root
                .get("vcodec")
                .and_then(Value::as_str)
                .map(str::to_string),
            acodec: root
                .get("acodec")
                .and_then(Value::as_str)
                .map(str::to_string),
            bitrate: root
                .get("tbr")
                .and_then(Value::as_f64)
                .map(|t| (t * 1000.0) as u64),
            size: root
                .get("filesize")
                .or_else(|| root.get("filesize_approx"))
                .and_then(Value::as_u64),
            url: Some(url.to_string()),
            backup_urls: Vec::new(),
            headers: collect_headers(root),
            needs_login: false,
            extract_audio_from: None,
            note: None,
        });
    }

    if formats.is_empty() {
        return Err(VdError::NoFormat);
    }

    let mut warnings = Vec::new();
    if formats.iter().any(|f| f.url.is_none()) {
        warnings.push("部分格式需要 yt-dlp 在下载时动态解析，已保留在列表中。".into());
    }

    Ok(MediaInfo {
        site: Site::from_url(source_url),
        source_url: source_url.to_string(),
        title,
        author,
        cover,
        duration,
        formats,
        engine: "ytdlp".into(),
        requires_login: false,
        warnings,
    })
}

fn parse_format(format: &Value, duration: Option<f64>) -> Option<MediaFormat> {
    let id = format.get("format_id").and_then(Value::as_str)?.to_string();
    let ext = format
        .get("ext")
        .and_then(Value::as_str)
        .unwrap_or("mp4")
        .to_string();

    // 跳过故事板和纯文本清单。
    if id.starts_with("sb") || ext == "mhtml" {
        return None;
    }

    let vcodec = format.get("vcodec").and_then(Value::as_str);
    let acodec = format.get("acodec").and_then(Value::as_str);

    let kind = match (vcodec, acodec) {
        (Some("none"), _) => StreamKind::AudioOnly,
        (_, Some("none")) => StreamKind::VideoOnly,
        (None, Some(_)) => StreamKind::AudioOnly,
        _ => StreamKind::Muxed,
    };

    // 没有任何编解码信息的格式通常是清单类，跳过。
    if vcodec.is_none() && acodec.is_none() {
        return None;
    }

    let width = format.get("width").and_then(Value::as_u64).map(|v| v as u32);
    let height = format.get("height").and_then(Value::as_u64).map(|v| v as u32);
    let fps = format.get("fps").and_then(Value::as_f64).map(|v| v as f32);
    let bitrate = format
        .get("tbr")
        .and_then(Value::as_f64)
        .map(|t| (t * 1000.0) as u64);

    let size = format
        .get("filesize")
        .or_else(|| format.get("filesize_approx"))
        .and_then(Value::as_u64)
        .or_else(|| match (bitrate, duration) {
            (Some(b), Some(d)) => Some((b as f64 * d / 8.0) as u64),
            _ => None,
        });

    let label = build_label(format, kind, height, fps, vcodec, acodec, &ext);

    Some(MediaFormat {
        id,
        kind,
        ext,
        label,
        width,
        height,
        fps,
        vcodec: vcodec.map(str::to_string),
        acodec: acodec.map(str::to_string),
        bitrate,
        size,
        url: format.get("url").and_then(Value::as_str).map(str::to_string),
        backup_urls: Vec::new(),
        headers: collect_headers(format),
        needs_login: false,
        extract_audio_from: None,
        note: format
            .get("format_note")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

#[allow(clippy::too_many_arguments)]
fn build_label(
    format: &Value,
    kind: StreamKind,
    height: Option<u32>,
    fps: Option<f32>,
    vcodec: Option<&str>,
    acodec: Option<&str>,
    ext: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();

    match kind {
        StreamKind::AudioOnly => {
            parts.push("音频".into());
            if let Some(abr) = format.get("abr").and_then(Value::as_f64) {
                parts.push(format!("{abr:.0}kbps"));
            }
        }
        _ => {
            match height {
                Some(h) => {
                    let fps_text = match fps {
                        Some(f) if f >= 50.0 => format!("{f:.0}"),
                        _ => String::new(),
                    };
                    parts.push(format!("{h}P{fps_text}"));
                }
                None => {
                    if let Some(note) = format.get("format_note").and_then(Value::as_str) {
                        parts.push(note.to_string());
                    } else {
                        parts.push("视频".into());
                    }
                }
            }
            if let Some(codec) = vcodec.filter(|c| *c != "none") {
                parts.push(short_codec(codec));
            }
            if matches!(kind, StreamKind::Muxed)
                && let Some(codec) = acodec.filter(|c| *c != "none")
            {
                parts.push(short_codec(codec));
            }
        }
    }

    parts.push(ext.to_uppercase());
    parts.join(" · ")
}

fn short_codec(codec: &str) -> String {
    let lower = codec.to_ascii_lowercase();
    if lower.starts_with("avc") || lower.contains("h264") {
        "H.264".into()
    } else if lower.starts_with("hev") || lower.starts_with("hvc") || lower.contains("h265") {
        "H.265".into()
    } else if lower.starts_with("av01") || lower.contains("av1") {
        "AV1".into()
    } else if lower.starts_with("vp9") || lower.starts_with("vp09") {
        "VP9".into()
    } else if lower.starts_with("mp4a") || lower.contains("aac") {
        "AAC".into()
    } else if lower.starts_with("opus") {
        "Opus".into()
    } else if lower.starts_with("mp3") {
        "MP3".into()
    } else {
        codec.to_uppercase()
    }
}

fn collect_headers(format: &Value) -> Vec<(String, String)> {
    format
        .get("http_headers")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|v| (key.clone(), v.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_split_streams() {
        let info = parse_info(
            &json!({
                "title": "测试",
                "duration": 100.0,
                "formats": [
                    {"format_id": "80", "ext": "mp4", "vcodec": "avc1", "acodec": "none",
                     "height": 1080, "fps": 60.0, "tbr": 2000.0, "url": "https://a/v"},
                    {"format_id": "30280", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2",
                     "abr": 192.0, "url": "https://a/a"},
                    {"format_id": "sb0", "ext": "mhtml", "vcodec": "none", "acodec": "none"}
                ]
            }),
            "https://www.bilibili.com/video/BV1xx411c7mD",
        )
        .unwrap();

        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.formats[0].kind, StreamKind::VideoOnly);
        assert_eq!(info.formats[1].kind, StreamKind::AudioOnly);
        assert!(info.has_split_streams());
        assert!(info.formats[0].label.contains("1080P60"));
        // 没有 filesize 时按码率估算
        assert_eq!(
            info.formats[0].size,
            Some((2000.0 * 1000.0 * 100.0 / 8.0) as u64)
        );
    }

    #[test]
    fn uses_top_level_url_when_no_formats() {
        let info = parse_info(
            &json!({"title": "单文件", "url": "https://a/v.mp4", "ext": "mp4"}),
            "https://example.com/v",
        )
        .unwrap();
        assert_eq!(info.formats.len(), 1);
        assert_eq!(info.formats[0].kind, StreamKind::Muxed);
    }
}
