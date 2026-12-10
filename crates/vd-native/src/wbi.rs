//! B站 WBI 签名。
//!
//! B 站在 2023 年之后对部分接口要求带 `wts` 与 `w_rid` 参数，
//! 签名密钥来自导航接口返回的两张图片文件名。

use std::collections::BTreeMap;

use md5::{Digest, Md5};
use serde_json::Value;

use vd_core::auth::Credentials;
use vd_core::{Result, VdError};

const NAV_URL: &str = "https://api.bilibili.com/x/web-interface/nav";

/// 拼接 img_key 与 sub_key 后按此表重排，取前 32 位得到 mixin_key。
const MIXIN_KEY_ENC_TAB: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

#[derive(Clone)]
pub struct Wbi {
    mixin_key: String,
}

impl Wbi {
    /// 从导航接口取密钥。未登录时接口返回 -101，但 `wbi_img` 仍然可用。
    pub async fn fetch(client: &reqwest::Client, creds: Option<&Credentials>) -> Result<Self> {
        let mut request = client
            .get(NAV_URL)
            .header("Referer", "https://www.bilibili.com/");
        if let Some(creds) = creds.filter(|c| !c.is_empty()) {
            request = request.header("Cookie", creds.cookie_header());
        }

        let response = request.send().await?;
        let json: Value = response.json().await?;

        let wbi_img = json
            .get("data")
            .and_then(|d| d.get("wbi_img"))
            .ok_or_else(|| VdError::parse("导航接口未返回 wbi_img"))?;

        let img_key = file_stem(wbi_img.get("img_url").and_then(Value::as_str));
        let sub_key = file_stem(wbi_img.get("sub_url").and_then(Value::as_str));

        if img_key.is_empty() || sub_key.is_empty() {
            return Err(VdError::parse("导航接口返回的 wbi 图片地址为空"));
        }

        Ok(Self::from_keys(&img_key, &sub_key))
    }

    pub fn from_keys(img_key: &str, sub_key: &str) -> Self {
        let raw: Vec<char> = format!("{img_key}{sub_key}").chars().collect();
        let mixed: String = MIXIN_KEY_ENC_TAB
            .iter()
            .filter_map(|&index| raw.get(index).copied())
            .take(32)
            .collect();
        Self { mixin_key: mixed }
    }

    /// 给参数表补上 `wts` 与 `w_rid`。
    pub fn sign(&self, mut params: BTreeMap<String, String>) -> BTreeMap<String, String> {
        let wts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        params.insert("wts".to_string(), wts.to_string());

        let query = params
            .iter()
            .map(|(key, value)| format!("{}={}", encode_component(key), encode_component(value)))
            .collect::<Vec<_>>()
            .join("&");

        let mut hasher = Md5::new();
        hasher.update(format!("{query}{}", self.mixin_key).as_bytes());
        let digest = hasher.finalize();
        let w_rid: String = digest.iter().map(|b| format!("{b:02x}")).collect();

        params.insert("w_rid".to_string(), w_rid);
        params
    }
}

/// 取 URL 文件名去掉扩展名的部分。
fn file_stem(url: Option<&str>) -> String {
    let Some(url) = url else {
        return String::new();
    };
    url.rsplit('/')
        .next()
        .and_then(|name| name.split('.').next())
        .unwrap_or_default()
        .to_string()
}

/// 等价于 JS 的 `encodeURIComponent`。
fn encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixin_key_is_32_chars() {
        let wbi = Wbi::from_keys(
            "7cd084941338484aae1ad9425b84077c",
            "4932caff0ff746eab6f01bf08b70ac45",
        );
        assert_eq!(wbi.mixin_key.chars().count(), 32);
    }

    #[test]
    fn sign_appends_wts_and_wrid() {
        let wbi = Wbi::from_keys(
            "7cd084941338484aae1ad9425b84077c",
            "4932caff0ff746eab6f01bf08b70ac45",
        );
        let mut params = BTreeMap::new();
        params.insert("bvid".to_string(), "BV1xx411c7mD".to_string());
        let signed = wbi.sign(params);
        assert!(signed.contains_key("wts"));
        assert_eq!(signed.get("w_rid").unwrap().len(), 32);
    }

    #[test]
    fn encode_component_escapes_reserved() {
        assert_eq!(encode_component("a b"), "a%20b");
        assert_eq!(encode_component("a-b_c.d~e"), "a-b_c.d~e");
    }
}
