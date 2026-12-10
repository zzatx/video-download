use std::sync::OnceLock;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use crate::Result;

/// 桌面浏览器 UA，多数站点用它最稳。
pub const DESKTOP_UA: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 移动端 UA，抖音分享页需要。
pub const MOBILE_UA: &str =
    "Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1";

fn build(ua: &str, long_lived: bool) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(ua)
        .redirect(reqwest::redirect::Policy::limited(10))
        .connect_timeout(std::time::Duration::from_secs(20));

    if !long_lived {
        builder = builder.timeout(std::time::Duration::from_secs(45));
    } else {
        // 下载用：只限制「读不到任何数据」的空闲时间，避免大文件被整体超时掐断。
        builder = builder.read_timeout(std::time::Duration::from_secs(120));
    }

    Ok(builder.build()?)
}

/// 解析接口用的共享客户端。
pub fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| build(DESKTOP_UA, false).expect("构造 HTTP 客户端失败"))
}

/// 下载大文件用的共享客户端。
pub fn download_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| build(DESKTOP_UA, true).expect("构造下载客户端失败"))
}

/// 需要自定义 UA 的场景（如抖音移动端页面）。
pub fn client_with_ua(ua: &str) -> Result<reqwest::Client> {
    build(ua, false)
}

/// 把 (名称, 值) 列表转成请求头，非法项直接跳过。
pub fn to_header_map(headers: &[(String, String)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            map.insert(name, value);
        }
    }
    map
}
