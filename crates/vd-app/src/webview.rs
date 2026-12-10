//! 内置网页登录窗口。
//!
//! 用 wry 在 GPUI 窗口里挂一个子 WebView，让用户像平时一样登录；
//! 登录完成后从 WebView 的 Cookie 存储里读出凭据。

use std::time::Duration;

use gpui::{App, Context, Task, Window, div, prelude::*, px};
use raw_window_handle::HasWindowHandle;

use vd_core::auth::{CredentialStore, Credentials};
use vd_core::http::DESKTOP_UA;
use vd_core::model::Site;

use crate::theme;

/// 登录成功后的回调。
pub type DoneFn = Box<dyn Fn(Credentials, &mut App) + 'static>;

/// 登录页地址。
fn login_url(site: &Site) -> &'static str {
    match site {
        Site::Bilibili => "https://passport.bilibili.com/login",
        Site::Douyin => "https://www.douyin.com/",
        _ => "https://www.bilibili.com/",
    }
}

/// 判定「已登录」所需的 Cookie 名，任一命中即可。
fn required_cookies(site: &Site) -> &'static [&'static str] {
    match site {
        Site::Bilibili => &["SESSDATA"],
        Site::Douyin => &["sessionid", "sid_tt"],
        _ => &["SESSDATA"],
    }
}

/// Cookie 域是否属于该站点。
fn domain_matches(cookie_domain: &str, site: &Site) -> bool {
    let cookie_domain = cookie_domain.trim_start_matches('.');
    let site_domain = site.cookie_domain().trim_start_matches('.');
    cookie_domain == site_domain || cookie_domain.ends_with(&format!(".{site_domain}"))
}

/// 内置登录视图。
pub struct WebLoginView {
    site: Site,
    webview: Option<wry::WebView>,
    status: String,
    finished: bool,
    on_done: Option<DoneFn>,
    _poll: Task<()>,
}

impl WebLoginView {
    pub fn new(
        site: Site,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_done: DoneFn,
    ) -> Self {
        let (webview, status) = match build_webview(&site, window) {
            Ok(webview) => (
                Some(webview),
                "请在页面中完成登录，检测到登录状态后会自动保存凭据。".to_string(),
            ),
            Err(err) => (
                None,
                format!("内置浏览器创建失败：{err}。请改用「粘贴 Cookie」方式登录。"),
            ),
        };

        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(1))
                    .await;
                let keep = this.update(cx, |this, cx| this.check(cx)).unwrap_or(false);
                if !keep {
                    break;
                }
            }
        });

        Self {
            site,
            webview,
            status,
            finished: false,
            on_done: Some(on_done),
            _poll: poll,
        }
    }

    /// 检查是否已登录。返回 false 表示轮询可以结束。
    fn check(&mut self, cx: &mut Context<Self>) -> bool {
        if self.finished {
            return false;
        }
        let Some(webview) = self.webview.as_ref() else {
            return false;
        };
        let Ok(cookies) = webview.cookies() else {
            return true;
        };

        let required = required_cookies(&self.site);
        let has_login = cookies
            .iter()
            .any(|c| required.contains(&c.name()) && !c.value().is_empty());
        if !has_login {
            return true;
        }

        let collected: Vec<(String, String)> = cookies
            .iter()
            .filter(|c| domain_matches(c.domain().unwrap_or_default(), &self.site))
            .map(|c| (c.name().to_string(), c.value().to_string()))
            .collect();

        let creds = Credentials {
            site: self.site.key().to_string(),
            cookies: collected,
            user_agent: Some(DESKTOP_UA.to_string()),
            label: Some(format!("{} 网页登录", self.site.display())),
            obtained_at: Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
            ),
        };

        let _ = CredentialStore::new().save(&creds);

        self.finished = true;
        self.status = format!(
            "登录成功，已保存 {} 项凭据。可以关闭此窗口。",
            creds.cookies.len()
        );
        if let Some(webview) = self.webview.as_ref() {
            let _ = webview.set_visible(false);
        }
        if let Some(callback) = self.on_done.take() {
            callback(creds, cx);
        }
        cx.notify();
        false
    }
}

impl Render for WebLoginView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::bg())
            .child(
                div()
                    .px(px(14.))
                    .py(px(9.))
                    .border_b_1()
                    .border_color(theme::border())
                    .bg(theme::panel())
                    .text_size(px(13.))
                    .text_color(if self.finished {
                        theme::success()
                    } else {
                        theme::text_muted()
                    })
                    .child(self.status.clone()),
            )
            .child(div().flex_1())
    }
}

/// 在 GPUI 窗口里创建铺满的子 WebView。
fn build_webview(site: &Site, window: &mut Window) -> anyhow::Result<wry::WebView> {
    let handle = window.window_handle()?;
    let size = window.viewport_size();
    let scale = window.scale_factor() as f64;

    let bounds = wry::Rect {
        position: dpi::PhysicalPosition::new(0.0, 0.0).into(),
        size: dpi::PhysicalSize::new(
            f64::from(size.width) * scale,
            f64::from(size.height) * scale,
        )
        .into(),
    };

    let webview = wry::WebViewBuilder::new()
        .with_url(login_url(site))
        .with_user_agent(DESKTOP_UA)
        .with_bounds(bounds)
        .with_devtools(cfg!(debug_assertions))
        .build_as_child(&handle)?;

    Ok(webview)
}
