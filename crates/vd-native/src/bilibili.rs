//! B站解析：视频信息、DASH 分轨、清晰度列表、扫码登录。

use std::collections::BTreeMap;

use serde_json::Value;

use vd_core::auth::Credentials;
use vd_core::http::DESKTOP_UA;
use vd_core::model::{MediaFormat, MediaInfo, Site, StreamKind};
use vd_core::{http, Result, VdError};

use crate::wbi::Wbi;

const VIEW_URL: &str = "https://api.bilibili.com/x/web-interface/view";
const PLAYURL_URL: &str = "https://api.bilibili.com/x/player/wbi/playurl";
const NAV_URL: &str = "https://api.bilibili.com/x/web-interface/nav";
const QR_GENERATE_URL: &str = "https://passport.bilibili.com/x/passport-login/web/qrcode/generate";
const QR_POLL_URL: &str = "https://passport.bilibili.com/x/passport-login/web/qrcode/poll";
const REFERER: &str = "https://www.bilibili.com/";

/// B站视频标识。
#[derive(Debug, Clone)]
pub struct VideoId {
    pub bvid: Option<String>,
    pub aid: Option<u64>,
    /// 分 P 序号，从 1 开始。
    pub page: u32,
}

/// 从链接里提取 bvid / aid / 分 P。
pub fn extract_id(url: &str) -> Option<VideoId> {
    let bvid = regex::Regex::new(r"(BV[0-9A-Za-z]{10})")
        .ok()?
        .captures(url)
        .map(|c| c[1].to_string());
    let aid = regex::Regex::new(r"(?i)/video/av(\d+)")
        .ok()?
        .captures(url)
        .and_then(|c| c[1].parse::<u64>().ok());
    let page = regex::Regex::new(r"[?&]p=(\d+)")
        .ok()
        .and_then(|re| re.captures(url))
        .and_then(|c| c[1].parse::<u32>().ok())
        .unwrap_or(1);

    if bvid.is_none() && aid.is_none() {
        return None;
    }
    Some(VideoId { bvid, aid, page })
}

/// 跟随 b23.tv 短链拿到真实地址。
pub async fn resolve_short_link(client: &reqwest::Client, url: &str) -> Result<String> {
    let response = client.get(url).send().await?;
    Ok(response.url().to_string())
}

/// 解析入口。
pub async fn probe(
    client: &reqwest::Client,
    url: &str,
    creds: Option<&Credentials>,
) -> Result<MediaInfo> {
    let mut target = url.to_string();
    if target.contains("b23.tv") {
        target = resolve_short_link(client, &target).await?;
    }

    let id = extract_id(&target)
        .ok_or_else(|| VdError::Unsupported(format!("无法从链接中识别 B 站视频：{target}")))?;

    let logged_in = creds.map(|c| !c.is_empty()).unwrap_or(false);
    let wbi = Wbi::fetch(client, creds).await?;

    let view = fetch_view(client, &id, creds).await?;
    let (title, pages, owner, pic, duration) = parse_view(&view, id.page)?;

    let cid = pages
        .get(id.page as usize - 1)
        .map(|p| p.cid)
        .or_else(|| pages.first().map(|p| p.cid))
        .ok_or_else(|| VdError::parse("接口未返回分 P 信息"))?;

    let playurl = fetch_playurl(client, &id, cid, creds, &wbi).await?;

    let mut formats = Vec::new();
    let mut warnings = Vec::new();
    build_formats(&playurl, duration, &mut formats, &mut warnings);

    if formats.is_empty() {
        return Err(VdError::NoFormat);
    }

    if !logged_in {
        warnings.push("未登录时 B 站只返回低清晰度，登录后可解锁 1080P 及以上。".into());
    }

    Ok(MediaInfo {
        site: Site::Bilibili,
        source_url: target,
        title,
        author: owner,
        cover: pic,
        duration: Some(duration),
        formats,
        engine: "native-bilibili".into(),
        requires_login: false,
        warnings,
    })
}

struct PageInfo {
    cid: u64,
    part: String,
    duration: f64,
}

fn parse_view(
    view: &Value,
    page: u32,
) -> Result<(String, Vec<PageInfo>, Option<String>, Option<String>, f64)> {
    let code = view.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        let message = view
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("未知错误");
        return Err(match code {
            -101 | 62002 | 62004 => VdError::auth(format!("B 站接口返回 {code}：{message}")),
            _ => VdError::parse(format!("B 站接口返回 {code}：{message}")),
        });
    }

    let data = view
        .get("data")
        .ok_or_else(|| VdError::parse("view 接口缺少 data"))?;

    let base_title = data
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("未命名视频")
        .to_string();

    let pages: Vec<PageInfo> = data
        .get("pages")
        .and_then(Value::as_array)
        .map(|pages| {
            pages
                .iter()
                .map(|p| PageInfo {
                    cid: p.get("cid").and_then(Value::as_u64).unwrap_or(0),
                    part: p
                        .get("part")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    duration: p.get("duration").and_then(Value::as_f64).unwrap_or(0.0),
                })
                .collect()
        })
        .unwrap_or_default();

    let selected = pages.get(page as usize - 1);
    let duration = selected
        .map(|p| p.duration)
        .filter(|d| *d > 0.0)
        .or_else(|| data.get("duration").and_then(Value::as_f64))
        .unwrap_or(0.0);

    // 多 P 视频把分 P 标题带上，方便区分。
    let title = match selected {
        Some(p) if pages.len() > 1 && !p.part.is_empty() => {
            format!("{base_title} - P{page} {part}", part = p.part)
        }
        _ => base_title,
    };

    let owner = data
        .get("owner")
        .and_then(|o| o.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let pic = data
        .get("pic")
        .and_then(Value::as_str)
        .map(|p| if p.starts_with("http://") { p.replace("http://", "https://") } else { p.to_string() });

    Ok((title, pages, owner, pic, duration))
}

async fn fetch_view(
    client: &reqwest::Client,
    id: &VideoId,
    creds: Option<&Credentials>,
) -> Result<Value> {
    let mut request = client.get(VIEW_URL).header("Referer", REFERER);
    if let Some(bvid) = &id.bvid {
        request = request.query(&[("bvid", bvid.as_str())]);
    } else if let Some(aid) = id.aid {
        request = request.query(&[("aid", &aid.to_string())]);
    }
    if let Some(creds) = creds.filter(|c| !c.is_empty()) {
        request = request.header("Cookie", creds.cookie_header());
    }
    Ok(request.send().await?.json().await?)
}

async fn fetch_playurl(
    client: &reqwest::Client,
    id: &VideoId,
    cid: u64,
    creds: Option<&Credentials>,
    wbi: &Wbi,
) -> Result<Value> {
    let mut params: BTreeMap<String, String> = BTreeMap::new();
    params.insert("cid".into(), cid.to_string());
    // fnval=4048 请求 DASH 分轨，fourk=1 允许 4K。
    params.insert("fnval".into(), "4048".into());
    params.insert("fnver".into(), "0".into());
    params.insert("fourk".into(), "1".into());
    // qn 指定最高清晰度，实际返回受账号权限限制。
    params.insert("qn".into(), "127".into());
    if let Some(bvid) = &id.bvid {
        params.insert("bvid".into(), bvid.clone());
    }
    if let Some(aid) = id.aid {
        params.insert("avid".into(), aid.to_string());
    }

    let signed = wbi.sign(params);

    let mut request = client
        .get(PLAYURL_URL)
        .header("Referer", REFERER)
        .query(&signed);
    if let Some(creds) = creds.filter(|c| !c.is_empty()) {
        request = request.header("Cookie", creds.cookie_header());
    }

    let json: Value = request.send().await?.json().await?;
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        let message = json
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("未知错误");
        return Err(match code {
            -101 | -10403 | 87007 => VdError::auth(format!("B 站播放接口返回 {code}：{message}")),
            _ => VdError::parse(format!("B 站播放接口返回 {code}：{message}")),
        });
    }
    Ok(json)
}

fn default_headers() -> Vec<(String, String)> {
    vec![
        ("Referer".to_string(), REFERER.to_string()),
        ("User-Agent".to_string(), DESKTOP_UA.to_string()),
    ]
}

fn build_formats(
    playurl: &Value,
    duration: f64,
    formats: &mut Vec<MediaFormat>,
    warnings: &mut Vec<String>,
) {
    let Some(data) = playurl.get("data") else {
        return;
    };

    let accept_quality: Vec<i64> = data
        .get("accept_quality")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let accept_description: Vec<String> = data
        .get("accept_description")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut returned_qualities: Vec<i64> = Vec::new();

    if let Some(dash) = data.get("dash") {
        for video in dash
            .get("video")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let qn = video.get("id").and_then(Value::as_i64).unwrap_or(0);
            returned_qualities.push(qn);

            let codecs = video
                .get("codecs")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let url = video
                .get("baseUrl")
                .or_else(|| video.get("base_url"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let backups = video
                .get("backupUrl")
                .or_else(|| video.get("backup_url"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();

            let bandwidth = video.get("bandwidth").and_then(Value::as_u64);
            let fps = video
                .get("frameRate")
                .or_else(|| video.get("frame_rate"))
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<f32>().ok());

            formats.push(MediaFormat {
                id: format!("v{qn}-{}", codec_tag(&codecs)),
                kind: StreamKind::VideoOnly,
                ext: "mp4".into(),
                label: format!("{} · {}", quality_name(qn), short_codec(&codecs)),
                width: video.get("width").and_then(Value::as_u64).map(|v| v as u32),
                height: video.get("height").and_then(Value::as_u64).map(|v| v as u32),
                fps,
                vcodec: Some(codecs.clone()),
                acodec: None,
                bitrate: bandwidth,
                size: bandwidth.map(|b| (b as f64 * duration / 8.0) as u64),
                url,
                backup_urls: backups,
                headers: default_headers(),
                needs_login: false,
                extract_audio_from: None,
                note: None,
            });
        }

        for audio in dash
            .get("audio")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let audio_id = audio.get("id").and_then(Value::as_i64).unwrap_or(0);
            let codecs = audio
                .get("codecs")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let bandwidth = audio.get("bandwidth").and_then(Value::as_u64);
            let url = audio
                .get("baseUrl")
                .or_else(|| audio.get("base_url"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let backups = audio
                .get("backupUrl")
                .or_else(|| audio.get("backup_url"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();

            formats.push(MediaFormat {
                id: format!("a{audio_id}"),
                kind: StreamKind::AudioOnly,
                ext: "m4a".into(),
                label: format!(
                    "音频 · {} · {}kbps",
                    short_codec(&codecs),
                    bandwidth.unwrap_or(0) / 1000
                ),
                width: None,
                height: None,
                fps: None,
                vcodec: None,
                acodec: Some(codecs),
                bitrate: bandwidth,
                size: bandwidth.map(|b| (b as f64 * duration / 8.0) as u64),
                url,
                backup_urls: backups,
                headers: default_headers(),
                needs_login: false,
                extract_audio_from: None,
                note: None,
            });
        }
    }

    // 非 DASH 回退：整段 MP4/FLV 已封装音视频。
    if formats.is_empty()
        && let Some(durl) = data.get("durl").and_then(Value::as_array)
    {
        for (index, item) in durl.iter().enumerate() {
            let url = item
                .get("url")
                .and_then(Value::as_str)
                .map(str::to_string);
            let backups = item
                .get("backup_url")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let size = item.get("size").and_then(Value::as_u64);
            let format = item
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("mp4")
                .to_lowercase();
            let ext = if format.contains("flv") { "flv" } else { "mp4" };
            let qn = data.get("quality").and_then(Value::as_i64).unwrap_or(0);

            formats.push(MediaFormat {
                id: format!("d{index}"),
                kind: StreamKind::Muxed,
                ext: ext.into(),
                label: format!("{} · 音视频合一", quality_name(qn)),
                width: None,
                height: None,
                fps: None,
                vcodec: None,
                acodec: None,
                bitrate: None,
                size,
                url,
                backup_urls: backups,
                headers: default_headers(),
                needs_login: false,
                extract_audio_from: None,
                note: None,
            });
        }
    }

    // 把接口声明支持、但当前账号拿不到的清晰度列成「需登录」占位项。
    for (index, qn) in accept_quality.iter().enumerate() {
        if returned_qualities.contains(qn) {
            continue;
        }
        let name = accept_description
            .get(index)
            .cloned()
            .unwrap_or_else(|| quality_name(*qn).to_string());
        formats.push(MediaFormat {
            id: format!("v{qn}-locked"),
            kind: StreamKind::VideoOnly,
            ext: "mp4".into(),
            label: format!("{name} · 需登录"),
            width: None,
            height: None,
            fps: None,
            vcodec: None,
            acodec: None,
            bitrate: None,
            size: None,
            url: None,
            backup_urls: Vec::new(),
            headers: default_headers(),
            needs_login: true,
            extract_audio_from: None,
            note: Some("登录 B 站账号后可用".into()),
        });
    }

    if !returned_qualities.is_empty() && !accept_quality.is_empty() {
        let best_returned = returned_qualities.iter().copied().max().unwrap_or(0);
        let best_accepted = accept_quality.iter().copied().max().unwrap_or(0);
        if best_returned < best_accepted {
            warnings.push(format!(
                "当前账号最高可取 {best_returned}，接口声明支持到 {best_accepted}，更高清晰度需要登录或大会员。"
            ));
        }
    }

    // 视频流按画质从高到低排，音频排在后面。
    formats.sort_by(|a, b| {
        let a_video = a.kind == StreamKind::VideoOnly;
        let b_video = b.kind == StreamKind::VideoOnly;
        match (a_video, b_video) {
            (true, true) => b.quality_key().cmp(&a.quality_key()),
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (false, false) => b.audio_key().cmp(&a.audio_key()),
        }
    });
}

pub fn quality_name(qn: i64) -> &'static str {
    match qn {
        127 => "8K 超高清",
        126 => "杜比视界",
        125 => "HDR 真彩",
        120 => "4K 超清",
        116 => "1080P60",
        112 => "1080P+",
        80 => "1080P 高清",
        74 => "720P60",
        64 => "720P 高清",
        32 => "480P 清晰",
        16 => "360P 流畅",
        6 => "240P 极速",
        _ => "未知清晰度",
    }
}

fn codec_tag(codecs: &str) -> String {
    let lower = codecs.to_ascii_lowercase();
    if lower.starts_with("avc") {
        "avc".into()
    } else if lower.starts_with("hev") || lower.starts_with("hvc") {
        "hev".into()
    } else if lower.starts_with("av01") {
        "av1".into()
    } else {
        "other".into()
    }
}

fn short_codec(codecs: &str) -> String {
    match codec_tag(codecs).as_str() {
        "avc" => "H.264".into(),
        "hev" => "H.265".into(),
        "av1" => "AV1".into(),
        _ => {
            if codecs.to_ascii_lowercase().starts_with("mp4a") {
                "AAC".into()
            } else {
                codecs.to_uppercase()
            }
        }
    }
}

/// 扫码登录会话。
#[derive(Debug, Clone)]
pub struct QrSession {
    pub url: String,
    pub key: String,
}

/// 扫码状态。
#[derive(Debug, Clone)]
pub enum QrStatus {
    /// 等待扫码。
    Waiting,
    /// 已扫码，等待手机端确认。
    Scanned,
    /// 登录成功，携带 Cookie。
    Confirmed { cookies: Vec<(String, String)> },
    /// 二维码过期，需要刷新。
    Expired,
    /// 其他错误。
    Failed(String),
}

/// 登录账号信息。
#[derive(Debug, Clone)]
pub struct Account {
    pub mid: Option<u64>,
    pub name: String,
    pub vip: bool,
}

/// 申请一个登录二维码。
pub async fn qr_generate(client: &reqwest::Client) -> Result<QrSession> {
    let json: Value = client
        .get(QR_GENERATE_URL)
        .header("Referer", "https://passport.bilibili.com/")
        .send()
        .await?
        .json()
        .await?;

    let data = json
        .get("data")
        .ok_or_else(|| VdError::parse("二维码接口缺少 data"))?;

    Ok(QrSession {
        url: data
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| VdError::parse("二维码接口缺少 url"))?
            .to_string(),
        key: data
            .get("qrcode_key")
            .and_then(Value::as_str)
            .ok_or_else(|| VdError::parse("二维码接口缺少 qrcode_key"))?
            .to_string(),
    })
}

/// 轮询扫码结果。成功后从响应头里取出 Cookie。
pub async fn qr_poll(client: &reqwest::Client, key: &str) -> Result<QrStatus> {
    let response = client
        .get(QR_POLL_URL)
        .header("Referer", "https://passport.bilibili.com/")
        .query(&[("qrcode_key", key)])
        .send()
        .await?;

    let cookies: Vec<(String, String)> = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|raw| raw.split(';').next())
        .filter_map(|pair| {
            pair.split_once('=')
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        })
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .collect();

    let json: Value = response.json().await?;
    let code = json
        .get("data")
        .and_then(|d| d.get("code"))
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let message = json
        .get("data")
        .and_then(|d| d.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    Ok(match code {
        0 => {
            if cookies.is_empty() {
                QrStatus::Failed("登录成功但未取到 Cookie".into())
            } else {
                QrStatus::Confirmed { cookies }
            }
        }
        86038 => QrStatus::Expired,
        86090 => QrStatus::Waiting,
        86101 => QrStatus::Scanned,
        _ => QrStatus::Failed(format!("{code}：{message}")),
    })
}

/// 用凭据查询账号信息，同时验证登录是否有效。
pub async fn account(client: &reqwest::Client, creds: &Credentials) -> Result<Account> {
    let json: Value = client
        .get(NAV_URL)
        .header("Referer", REFERER)
        .header("Cookie", creds.cookie_header())
        .send()
        .await?
        .json()
        .await?;

    let data = json
        .get("data")
        .ok_or_else(|| VdError::parse("导航接口缺少 data"))?;
    let is_login = data
        .get("isLogin")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if !is_login {
        return Err(VdError::auth("B 站 Cookie 已失效，请重新登录"));
    }

    Ok(Account {
        mid: data.get("mid").and_then(Value::as_u64),
        name: data
            .get("uname")
            .and_then(Value::as_str)
            .unwrap_or("未知用户")
            .to_string(),
        vip: data
            .get("vipStatus")
            .and_then(Value::as_i64)
            .map(|v| v > 0)
            .unwrap_or(false),
    })
}

/// 构造带 B 站请求头的客户端。
pub fn client() -> Result<reqwest::Client> {
    http::client_with_ua(DESKTOP_UA)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 联网冒烟：申请登录二维码并轮询一次，验证接口连通与状态解析。
    ///
    /// 默认忽略，避免 CI 依赖外网。手动执行：
    /// `cargo test -p vd-native -- --ignored qr_login_roundtrip --nocapture`
    #[tokio::test]
    #[ignore = "需要联网"]
    async fn qr_login_roundtrip() {
        let client = client().expect("构造客户端失败");
        let session = qr_generate(&client).await.expect("申请二维码失败");

        println!("二维码地址：{}", session.url);
        println!("qrcode_key：{}", session.key);

        assert!(session.url.starts_with("https://"), "二维码地址异常：{}", session.url);
        assert!(session.url.contains(&session.key), "二维码地址里应带 qrcode_key");
        assert!(!session.key.is_empty());

        match qr_poll(&client, &session.key).await.expect("轮询失败") {
            QrStatus::Waiting | QrStatus::Scanned => println!("轮询状态正常（等待扫码）"),
            QrStatus::Expired => panic!("二维码刚生成就过期"),
            QrStatus::Confirmed { cookies } => panic!("无人扫码却登录成功：{cookies:?}"),
            QrStatus::Failed(message) => panic!("轮询返回错误：{message}"),
        }
    }
}
