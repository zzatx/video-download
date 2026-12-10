//! 抖音解析：短链还原、分享页 `_ROUTER_DATA` 提取、无水印地址与码率档位。

use serde_json::Value;

use vd_core::auth::Credentials;
use vd_core::http::{DESKTOP_UA, MOBILE_UA};
use vd_core::model::{MediaFormat, MediaInfo, Site, StreamKind};
use vd_core::{Result, VdError};

const REFERER: &str = "https://www.douyin.com/";

/// 解析入口。
pub async fn probe(
    client: &reqwest::Client,
    url: &str,
    creds: Option<&Credentials>,
) -> Result<MediaInfo> {
    let target = resolve_redirect(client, url).await?;
    let id = extract_id(&target)
        .ok_or_else(|| VdError::Unsupported(format!("无法从链接中识别抖音作品：{target}")))?;

    let item = fetch_item(client, &id, creds).await?;

    // 图集（图文）不是视频，直接说明。
    if item.get("images").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) {
        return Err(VdError::Unsupported(
            "该链接是图集（图文作品），暂不支持下载图片。".into(),
        ));
    }

    let title = item
        .get("desc")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("未命名作品")
        .to_string();
    let author = item
        .get("author")
        .and_then(|a| a.get("nickname"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let video = item
        .get("video")
        .ok_or_else(|| VdError::parse("作品数据缺少 video 字段"))?;

    let duration_ms = video
        .get("duration")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let duration = duration_ms / 1000.0;

    let cover = video
        .get("cover")
        .or_else(|| video.get("origin_cover"))
        .and_then(|c| c.get("url_list"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut formats = build_formats(&item, video, duration);

    // 分享页多数只给一个默认地址，用 ratio 参数把各档清晰度补齐。
    let has_bitrate = video
        .get("bit_rate")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    if !has_bitrate {
        let extra = resolve_ratio_formats(client, video, duration).await;
        if !extra.is_empty() {
            formats.retain(|f| f.kind != StreamKind::Muxed);
            formats.extend(extra);
        }
    }

    if formats.is_empty() {
        return Err(VdError::NoFormat);
    }

    // 没有独立音轨时，提供「从视频里提取音频」的选项。
    // 选体积最小的档位，抽取音频不需要下载原始大文件。
    if !formats.iter().any(|f| f.kind == StreamKind::AudioOnly)
        && let Some(source) = formats
            .iter()
            .filter(|f| f.kind != StreamKind::AudioOnly)
            .min_by_key(|f| f.size.unwrap_or(u64::MAX))
            .map(|f| f.id.clone())
    {
        formats.push(MediaFormat {
            id: "extract-audio".into(),
            kind: StreamKind::AudioOnly,
            ext: "m4a".into(),
            label: "音频 · 从视频提取".into(),
            width: None,
            height: None,
            fps: None,
            vcodec: None,
            acodec: None,
            bitrate: None,
            size: None,
            url: None,
            backup_urls: Vec::new(),
            headers: headers(),
            needs_login: false,
            note: Some("该作品没有独立音轨，下载后自动抽取".into()),
            extract_audio_from: Some(source),
        });
    }

    // 画质从高到低，音频排最后。
    formats.sort_by(|a, b| {
        let a_video = a.kind != StreamKind::AudioOnly;
        let b_video = b.kind != StreamKind::AudioOnly;
        match (a_video, b_video) {
            (true, true) => b.quality_key().cmp(&a.quality_key()),
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (false, false) => b.audio_key().cmp(&a.audio_key()),
        }
    });

    let mut warnings = Vec::new();
    if creds.map(|c| c.is_empty()).unwrap_or(true) {
        warnings.push("未登录时部分作品或高码率档位可能不可用。".into());
    }

    Ok(MediaInfo {
        site: Site::Douyin,
        source_url: target,
        title,
        author,
        cover,
        duration: if duration > 0.0 { Some(duration) } else { None },
        formats,
        engine: "native-douyin".into(),
        requires_login: false,
        warnings,
    })
}

/// 跟随短链，拿到展开后的地址。
async fn resolve_redirect(client: &reqwest::Client, url: &str) -> Result<String> {
    let response = client.get(url).send().await?;
    Ok(response.url().to_string())
}

/// 从链接里提取作品 ID。
pub fn extract_id(url: &str) -> Option<String> {
    let patterns = [
        r"/video/(\d+)",
        r"/note/(\d+)",
        r"modal_id=(\d+)",
        r"aweme_id=(\d+)",
        r"/share/video/(\d+)",
    ];
    for pattern in patterns {
        if let Some(captures) = regex::Regex::new(pattern).ok().and_then(|re| re.captures(url)) {
            return Some(captures[1].to_string());
        }
    }
    None
}

/// 拉取分享页并从 `_ROUTER_DATA` 里取出作品数据。
async fn fetch_item(
    client: &reqwest::Client,
    id: &str,
    creds: Option<&Credentials>,
) -> Result<Value> {
    let mobile_url = format!("https://www.iesdouyin.com/share/video/{id}/");
    let desktop_url = format!("https://www.douyin.com/video/{id}");

    let mut last_error = VdError::parse("未能从抖音页面解析出作品数据");

    // 先试移动端分享页（结构最稳定），失败再试桌面页。
    for (url, ua) in [
        (mobile_url.as_str(), MOBILE_UA),
        (desktop_url.as_str(), DESKTOP_UA),
    ] {
        let mut request = client
            .get(url)
            .header("User-Agent", ua)
            .header("Referer", REFERER)
            .header("Accept-Language", "zh-CN,zh;q=0.9");
        if let Some(creds) = creds.filter(|c| !c.is_empty()) {
            request = request.header("Cookie", creds.cookie_header());
        }

        let response = match request.send().await {
            Ok(response) => response,
            Err(err) => {
                last_error = VdError::Http(err);
                continue;
            }
        };

        // 页面可能下发 ttwid 等 Cookie，带上再试一次能提高成功率。
        let extra_cookies: Vec<String> = response
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|raw| raw.split(';').next().map(str::to_string))
            .collect();

        let html = match response.text().await {
            Ok(html) => html,
            Err(err) => {
                last_error = VdError::Http(err);
                continue;
            }
        };

        match parse_router_data(&html) {
            Ok(item) => return Ok(item),
            Err(err) => {
                last_error = err;
                if !extra_cookies.is_empty() {
                    let cookie_header = extra_cookies.join("; ");
                    if let Ok(response) = client
                        .get(url)
                        .header("User-Agent", ua)
                        .header("Referer", REFERER)
                        .header("Cookie", cookie_header)
                        .send()
                        .await
                        && let Ok(html) = response.text().await
                        && let Ok(item) = parse_router_data(&html)
                    {
                        return Ok(item);
                    }
                }
            }
        }
    }

    Err(last_error)
}

/// 从 HTML 中取出 `_ROUTER_DATA` 并定位到作品条目。
fn parse_router_data(html: &str) -> Result<Value> {
    let re = regex::Regex::new(r"(?s)window\._ROUTER_DATA\s*=\s*(\{.*?\})\s*;?\s*</script>")
        .map_err(|e| VdError::parse(format!("正则构造失败：{e}")))?;

    let raw = re
        .captures(html)
        .map(|c| c[1].to_string())
        .ok_or_else(|| VdError::parse("页面中未找到 _ROUTER_DATA"))?;

    let router: Value =
        serde_json::from_str(&raw).map_err(|e| VdError::parse(format!("_ROUTER_DATA 解析失败：{e}")))?;

    let loader = router
        .get("loaderData")
        .and_then(Value::as_object)
        .ok_or_else(|| VdError::parse("_ROUTER_DATA 缺少 loaderData"))?;

    for (_, page) in loader {
        let Some(info) = page.get("videoInfoRes") else {
            continue;
        };
        if let Some(reason) = info.get("filter_list").and_then(Value::as_array).and_then(|a| a.first())
        {
            let text = reason
                .get("detail_msg")
                .or_else(|| reason.get("notice"))
                .and_then(Value::as_str)
                .unwrap_or("作品不可见");
            return Err(VdError::auth(format!("抖音返回：{text}")));
        }
        let item = info
            .get("item_list")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .cloned();
        if let Some(item) = item {
            return Ok(item);
        }
    }

    Err(VdError::auth(
        "抖音未返回作品数据，可能需要登录或作品已被删除。",
    ))
}

fn headers() -> Vec<(String, String)> {
    vec![
        ("Referer".to_string(), REFERER.to_string()),
        ("User-Agent".to_string(), MOBILE_UA.to_string()),
    ]
}

/// 把 playwm（带水印）换成 play（无水印）。
fn clean_url(url: &str) -> String {
    url.replace("/playwm/", "/play/")
}

fn url_list(addr: Option<&Value>) -> Vec<String> {
    addr.and_then(|a| a.get("url_list"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(clean_url)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

fn build_formats(item: &Value, video: &Value, duration: f64) -> Vec<MediaFormat> {
    let mut formats = Vec::new();

    // 码率档位列表：不同清晰度、H.264/H.265 各一条。
    for (index, entry) in video
        .get("bit_rate")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let play_addr = entry.get("play_addr");
        let urls = url_list(play_addr);
        let Some(primary) = urls.first().cloned() else {
            continue;
        };

        let bitrate = entry.get("bit_rate").and_then(Value::as_u64);
        let height = play_addr
            .and_then(|a| a.get("height"))
            .and_then(Value::as_u64)
            .map(|h| h as u32);
        let width = play_addr
            .and_then(|a| a.get("width"))
            .and_then(Value::as_u64)
            .map(|w| w as u32);
        let fps = entry
            .get("FPS")
            .and_then(Value::as_f64)
            .map(|f| f as f32);
        let size = play_addr
            .and_then(|a| a.get("data_size"))
            .and_then(Value::as_u64)
            .or_else(|| bitrate.map(|b| (b as f64 * duration / 8.0) as u64));

        let is_h265 = entry
            .get("is_h265")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            != 0
            || entry
                .get("is_bytevc1")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                != 0;
        let codec = if is_h265 { "H.265" } else { "H.264" };

        let label = match height {
            Some(h) => format!("{h}P · {codec}"),
            None => format!("码率 {}kbps · {codec}", bitrate.unwrap_or(0) / 1000),
        };

        formats.push(MediaFormat {
            id: format!("br{index}"),
            kind: StreamKind::Muxed,
            ext: "mp4".into(),
            label,
            width,
            height,
            fps,
            vcodec: Some(codec.to_string()),
            acodec: Some("AAC".into()),
            bitrate,
            size,
            url: Some(primary),
            backup_urls: urls.into_iter().skip(1).collect(),
            headers: headers(),
            needs_login: false,
            extract_audio_from: None,
            note: None,
        });
    }

    // 兜底：只有一个 play_addr 时也给出默认档位。
    if formats.is_empty() {
        let urls = url_list(video.get("play_addr"));
        if let Some(primary) = urls.first().cloned() {
            let height = video
                .get("play_addr")
                .and_then(|a| a.get("height"))
                .and_then(Value::as_u64)
                .map(|h| h as u32);
            formats.push(MediaFormat {
                id: "default".into(),
                kind: StreamKind::Muxed,
                ext: "mp4".into(),
                label: match height {
                    Some(h) => format!("{h}P · 默认"),
                    None => "默认清晰度".into(),
                },
                width: video
                    .get("play_addr")
                    .and_then(|a| a.get("width"))
                    .and_then(Value::as_u64)
                    .map(|w| w as u32),
                height,
                fps: None,
                vcodec: None,
                acodec: None,
                bitrate: None,
                size: None,
                url: Some(primary),
                backup_urls: urls.into_iter().skip(1).collect(),
                headers: headers(),
                needs_login: false,
                extract_audio_from: None,
                note: None,
            });
        }
    }

    // 原声音轨，用于「只下音频」。
    let music_urls = url_list(item.get("music").and_then(|m| m.get("play_url")));
    if let Some(primary) = music_urls.first().cloned() {
        let title = item
            .get("music")
            .and_then(|m| m.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("原声")
            .to_string();
        formats.push(MediaFormat {
            id: "music".into(),
            kind: StreamKind::AudioOnly,
            ext: "mp3".into(),
            label: format!("音频 · {title}"),
            width: None,
            height: None,
            fps: None,
            vcodec: None,
            acodec: None,
            bitrate: None,
            size: None,
            url: Some(primary),
            backup_urls: music_urls.into_iter().skip(1).collect(),
            headers: headers(),
            needs_login: false,
            extract_audio_from: None,
            note: Some("作品原声".into()),
        });
    }

    formats
}

/// 用 ratio 参数枚举清晰度，并探测每个档位的真实文件大小。
///
/// 抖音的播放接口支持 `ratio=1080p|720p|540p|default`，同一个 video_id
/// 会按档位重定向到不同的 CDN 文件。
async fn resolve_ratio_formats(
    client: &reqwest::Client,
    video: &Value,
    duration: f64,
) -> Vec<MediaFormat> {
    let Some(uri) = video
        .get("play_addr")
        .and_then(|a| a.get("uri"))
        .and_then(Value::as_str)
    else {
        return Vec::new();
    };

    let source_width = video.get("width").and_then(Value::as_u64).map(|w| w as u32);
    let source_height = video.get("height").and_then(Value::as_u64).map(|h| h as u32);

    let mut candidates: Vec<(&str, Option<u32>)> = vec![
        ("default", source_height),
        ("1080p", Some(1080)),
        ("720p", Some(720)),
        ("540p", Some(540)),
    ];
    // 源分辨率比档位还低时，这个档位没有意义。
    candidates.retain(|(_, height)| match (height, source_height) {
        (Some(height), Some(source)) => *height <= source,
        _ => true,
    });

    let mut out: Vec<MediaFormat> = Vec::new();
    let mut seen_sizes: Vec<u64> = Vec::new();

    for (ratio, height) in candidates {
        let url = format!(
            "https://aweme.snssdk.com/aweme/v1/play/?video_id={uri}&ratio={ratio}&line=0"
        );
        let Some(size) = probe_size(client, &url).await else {
            continue;
        };
        // 不同档位可能落到同一个文件，去重。
        if seen_sizes.contains(&size) {
            continue;
        }
        seen_sizes.push(size);

        let label = match (ratio, height) {
            ("default", Some(height)) => format!("{height}P · 原始画质"),
            ("default", None) => "原始画质".to_string(),
            (_, Some(height)) => format!("{height}P"),
            (_, None) => ratio.to_string(),
        };

        out.push(MediaFormat {
            id: format!("ratio-{ratio}"),
            kind: StreamKind::Muxed,
            ext: "mp4".into(),
            label,
            width: if ratio == "default" { source_width } else { None },
            height,
            fps: None,
            vcodec: None,
            acodec: None,
            bitrate: if duration > 0.0 {
                Some((size as f64 * 8.0 / duration) as u64)
            } else {
                None
            },
            size: Some(size),
            url: Some(url),
            backup_urls: Vec::new(),
            headers: headers(),
            needs_login: false,
            note: None,
            extract_audio_from: None,
        });
    }

    out
}

/// 发一个 1 字节的 Range 请求，从 `Content-Range` 里读出文件总大小。
async fn probe_size(client: &reqwest::Client, url: &str) -> Option<u64> {
    let response = client
        .get(url)
        .header("Range", "bytes=0-0")
        .header("Referer", REFERER)
        .header("User-Agent", MOBILE_UA)
        .send()
        .await
        .ok()?;

    if !response.status().is_success() {
        return None;
    }

    // Content-Range: bytes 0-0/34302246
    if let Some(range) = response.headers().get(reqwest::header::CONTENT_RANGE)
        && let Ok(text) = range.to_str()
        && let Some(total) = text.rsplit('/').next()
        && let Ok(total) = total.trim().parse::<u64>()
    {
        return Some(total);
    }

    response.content_length().filter(|len| *len > 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_id_from_variants() {
        assert_eq!(
            extract_id("https://www.douyin.com/video/7345678901234567890").as_deref(),
            Some("7345678901234567890")
        );
        assert_eq!(
            extract_id("https://www.iesdouyin.com/share/video/123/?region=CN").as_deref(),
            Some("123")
        );
        assert_eq!(
            extract_id("https://www.douyin.com/?modal_id=999").as_deref(),
            Some("999")
        );
        assert_eq!(extract_id("https://example.com/"), None);
    }

    #[test]
    fn cleans_watermark_path() {
        assert_eq!(
            clean_url("https://aweme.snssdk.com/aweme/v1/playwm/?video_id=1"),
            "https://aweme.snssdk.com/aweme/v1/play/?video_id=1"
        );
    }
}
