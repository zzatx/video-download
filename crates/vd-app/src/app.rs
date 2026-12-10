//! 主界面：链接解析、清晰度与格式选择、任务队列、登录面板。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Context, Entity, FontWeight, MouseButton, MouseUpEvent, ObjectFit, Task, Window, WindowBounds,
    WindowOptions, div, img, prelude::*, px, relative, size,
};
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use vd_core::auth::{CredentialStore, Credentials};
use vd_core::download::{CancelToken, DEFAULT_THREADS};
use vd_core::engine::{Downloader, Engine};
use vd_core::http;
use vd_core::media::Ffmpeg;
use vd_core::model::{
    AudioOutput, Container, DownloadOptions, MediaFormat, MediaInfo, Selection, Site, StreamKind,
    human_duration, human_size, human_speed,
};
use vd_core::task::{self, Stage, TaskEvent, TaskProgress, TaskRequest};
use vd_core::{Result as VdResult, VdError, paths};
use vd_native::{NativeDownloader, NativeEngine};
use vd_ytdlp::{YtDlpDownloader, YtDlpEngine};

use crate::qr::{self, QrMatrix};
use crate::text_input::TextInput;
use crate::theme;
use crate::webview::WebLoginView;

/// 解析引擎选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineChoice {
    Auto,
    Native,
    YtDlp,
}

impl EngineChoice {
    const ALL: [EngineChoice; 3] = [EngineChoice::Auto, EngineChoice::Native, EngineChoice::YtDlp];

    fn label(&self) -> &'static str {
        match self {
            EngineChoice::Auto => "自动",
            EngineChoice::Native => "自研解析",
            EngineChoice::YtDlp => "yt-dlp",
        }
    }
}

/// 下载内容模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DownloadMode {
    Both,
    VideoOnly,
    AudioOnly,
}

impl DownloadMode {
    const ALL: [DownloadMode; 3] = [
        DownloadMode::Both,
        DownloadMode::VideoOnly,
        DownloadMode::AudioOnly,
    ];

    fn label(&self) -> &'static str {
        match self {
            DownloadMode::Both => "音视频",
            DownloadMode::VideoOnly => "仅视频",
            DownloadMode::AudioOnly => "仅音频",
        }
    }
}

/// 一个下载任务在界面上的状态。
struct TaskItem {
    id: u64,
    title: String,
    progress: TaskProgress,
    outputs: Vec<PathBuf>,
    error: Option<String>,
    cancel: CancelToken,
    finished: bool,
}

/// B 站扫码登录状态。
struct QrState {
    matrix: Option<QrMatrix>,
    status: String,
}

/// 主视图。
pub struct AppView {
    url_input: Entity<TextInput>,
    cookie_input: Entity<TextInput>,
    dir_input: Entity<TextInput>,

    engine_choice: EngineChoice,
    probing: bool,
    probe_error: Option<String>,
    info: Option<MediaInfo>,
    cover_path: Option<PathBuf>,

    mode: DownloadMode,
    video_id: Option<String>,
    audio_id: Option<String>,
    mux: bool,
    container: Container,
    audio_output: AudioOutput,
    /// 并发下载线程数。
    threads: usize,

    tasks: Vec<TaskItem>,
    next_task_id: u64,

    login_site: Option<Site>,
    qr: Option<QrState>,
    qr_error: Option<String>,
    login_message: Option<String>,
    accounts: Vec<(Site, Option<String>)>,

    runtime: Arc<Runtime>,
    events: UnboundedSender<TaskEvent>,
    _event_pump: Option<Task<()>>,
}

impl AppView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let url_input = cx.new(|cx| TextInput::new("粘贴抖音 / B站 等视频链接，回车解析", cx));
        let cookie_input =
            cx.new(|cx| TextInput::new("粘贴 Cookie，例如 SESSDATA=xxx; bili_jct=yyy", cx));
        let dir_input = cx.new(|cx| TextInput::new("下载目录", cx));

        let runtime = Arc::new(
            Runtime::new().expect("无法创建 tokio 运行时"),
        );
        let (events, _rx) = unbounded_channel::<TaskEvent>();

        Self {
            url_input,
            cookie_input,
            dir_input,
            engine_choice: EngineChoice::Auto,
            probing: false,
            probe_error: None,
            info: None,
            cover_path: None,
            mode: DownloadMode::Both,
            video_id: None,
            audio_id: None,
            mux: true,
            container: Container::Mp4,
            audio_output: AudioOutput::Keep,
            threads: DEFAULT_THREADS,
            tasks: Vec::new(),
            next_task_id: 1,
            login_site: None,
            qr: None,
            qr_error: None,
            login_message: None,
            accounts: Vec::new(),
            runtime,
            events,
            _event_pump: None,
        }
    }

    /// 实体创建完成后调用：绑定输入回调、启动事件泵、加载账号。
    pub fn bind_inputs(&mut self, cx: &mut Context<Self>) {
        let app = cx.entity();

        let submit_app = app.clone();
        self.url_input.update(cx, |input, _| {
            input.on_submit(move |_text, cx| {
                submit_app.update(cx, |app, cx| app.start_probe(cx));
            });
        });

        // 改了链接就清掉上一次的报错。
        let change_app = app.clone();
        self.url_input.update(cx, |input, _| {
            input.on_change(move |_text, cx| {
                change_app.update(cx, |app, cx| {
                    if app.probe_error.is_some() {
                        app.probe_error = None;
                        cx.notify();
                    }
                });
            });
        });

        let dir_input = self.dir_input.clone();
        dir_input.update(cx, |input, cx| {
            input.set_content(paths::default_download_dir().to_string_lossy(), cx);
        });

        // 任务事件从 tokio 侧流回界面。
        let (tx, mut rx) = unbounded_channel::<TaskEvent>();
        self.events = tx;
        self._event_pump = Some(cx.spawn(async move |this, cx| {
            while let Some(event) = rx.recv().await {
                if this
                    .update(cx, |app, cx| {
                        app.apply_event(event);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));

        self.refresh_accounts(cx);
        cx.notify();
    }

    // ---------- 账号 ----------

    fn refresh_accounts(&mut self, cx: &mut Context<Self>) {
        let store = CredentialStore::new();
        // 钥匙串可用时，把历史上回退到本地文件的凭据迁进去。
        store.migrate();
        let mut accounts = Vec::new();
        for site in [Site::Bilibili, Site::Douyin] {
            let creds = store.load(site.key());
            accounts.push((site, creds.and_then(|c| c.label)));
        }
        self.accounts = accounts;
        cx.notify();
    }

    fn creds_for(&self, site: &Site) -> Option<Credentials> {
        CredentialStore::new().load(site.key())
    }

    // ---------- 解析 ----------

    fn start_probe(&mut self, cx: &mut Context<Self>) {
        let url = self.url_input.read(cx).content().trim().to_string();
        if url.is_empty() {
            self.probe_error = Some("请先粘贴视频链接".into());
            cx.notify();
            return;
        }

        self.probing = true;
        self.probe_error = None;
        self.info = None;
        self.cover_path = None;
        cx.notify();

        let choice = self.engine_choice;
        let creds = self.creds_for(&Site::from_url(&url));
        let (tx, rx) = oneshot::channel();

        self.runtime.spawn(async move {
            let result = probe_with(choice, &url, creds.as_ref()).await;
            let _ = tx.send(result);
        });

        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            this.update(cx, |app, cx| {
                app.apply_probe(result, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn apply_probe(&mut self, result: VdResult<(MediaInfo, Option<PathBuf>)>, cx: &mut Context<Self>) {
        self.probing = false;
        match result {
            Ok((info, cover)) => {
                self.probe_error = None;
                self.cover_path = cover;

                // 默认选中最高画质与最高码率音频。
                let best_video = info.best_video().map(|f| f.id.clone());
                let best_audio = info.best_audio().map(|f| f.id.clone());

                let best_is_muxed = info
                    .best_video()
                    .map(|f| f.kind == StreamKind::Muxed)
                    .unwrap_or(false);

                self.mode = if best_is_muxed {
                    DownloadMode::VideoOnly
                } else if best_audio.is_some() {
                    DownloadMode::Both
                } else {
                    DownloadMode::VideoOnly
                };
                self.mux = true;
                self.video_id = best_video;
                self.audio_id = best_audio;
                self.info = Some(info);
            }
            Err(err) => {
                self.probe_error = Some(err.to_string());
                self.info = None;
            }
        }
        cx.notify();
    }

    // ---------- 下载 ----------

    fn start_download(&mut self, cx: &mut Context<Self>) {
        let Some(info) = self.info.clone() else {
            return;
        };

        let selection = match self.mode {
            DownloadMode::Both => {
                let (Some(video), Some(audio)) = (self.video_id.clone(), self.audio_id.clone())
                else {
                    self.probe_error = Some("请选择视频清晰度和音频".into());
                    cx.notify();
                    return;
                };
                Selection::VideoAndAudio {
                    video,
                    audio,
                    mux: self.mux,
                }
            }
            DownloadMode::VideoOnly => {
                let Some(video) = self.video_id.clone() else {
                    self.probe_error = Some("请选择视频清晰度".into());
                    cx.notify();
                    return;
                };
                Selection::VideoOnly { video }
            }
            DownloadMode::AudioOnly => {
                let Some(audio) = self.audio_id.clone() else {
                    self.probe_error = Some("请选择音频".into());
                    cx.notify();
                    return;
                };
                Selection::AudioOnly { audio }
            }
        };

        // 需要登录的清晰度直接拦下。
        if let Some(format) = selected_format(&info, &selection)
            && format.needs_login
            && format.url.is_none()
        {
            self.probe_error = Some(format!(
                "「{}」需要登录后才能下载，请先登录对应账号。",
                format.label
            ));
            cx.notify();
            return;
        }

        let ffmpeg = match Ffmpeg::locate() {
            Ok(ffmpeg) => ffmpeg,
            Err(err) => {
                self.probe_error = Some(err.to_string());
                cx.notify();
                return;
            }
        };

        let creds = self.creds_for(&info.site);
        let downloader: Arc<dyn Downloader> = if info.engine == "ytdlp" {
            match YtDlpDownloader::with_options(&info.source_url, creds.as_ref(), self.threads) {
                Ok(downloader) => Arc::new(downloader),
                Err(err) => {
                    self.probe_error = Some(err.to_string());
                    cx.notify();
                    return;
                }
            }
        } else {
            Arc::new(NativeDownloader::with_options(creds.clone(), self.threads))
        };

        let output_dir = PathBuf::from(self.dir_input.read(cx).content().trim());
        let output_dir = if output_dir.as_os_str().is_empty() {
            paths::default_download_dir()
        } else {
            output_dir
        };

        let id = self.next_task_id;
        self.next_task_id += 1;

        let cancel = CancelToken::new();
        let request = TaskRequest {
            id,
            info: info.clone(),
            options: DownloadOptions {
                selection,
                container: self.container,
                audio_output: self.audio_output,
                output_dir,
            },
            downloader,
            ffmpeg,
            cancel: cancel.clone(),
            events: self.events.clone(),
        };

        self.tasks.push(TaskItem {
            id,
            title: info.title.clone(),
            progress: TaskProgress {
                stage: Stage::Preparing,
                message: "准备中".into(),
                ..Default::default()
            },
            outputs: Vec::new(),
            error: None,
            cancel,
            finished: false,
        });
        self.probe_error = None;
        cx.notify();

        self.runtime.spawn(async move {
            let _ = task::run(request).await;
        });
    }

    fn apply_event(&mut self, event: TaskEvent) {
        match event {
            TaskEvent::Progress { id, progress } => {
                if let Some(task) = self.tasks.iter_mut().find(|t| t.id == id) {
                    task.progress = progress;
                }
            }
            TaskEvent::Finished { id, outputs } => {
                if let Some(task) = self.tasks.iter_mut().find(|t| t.id == id) {
                    task.finished = true;
                    task.progress.stage = Stage::Done;
                    task.progress.fraction = Some(1.0);
                    task.progress.message = "已完成".into();
                    task.outputs = outputs;
                }
            }
            TaskEvent::Failed { id, error } => {
                if let Some(task) = self.tasks.iter_mut().find(|t| t.id == id) {
                    task.finished = true;
                    task.progress.stage = Stage::Failed;
                    task.error = Some(error);
                }
            }
            TaskEvent::Cancelled { id } => {
                if let Some(task) = self.tasks.iter_mut().find(|t| t.id == id) {
                    task.finished = true;
                    task.progress.stage = Stage::Cancelled;
                    task.progress.message = "已取消".into();
                }
            }
        }
    }

    fn cancel_task(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(task) = self.tasks.iter().find(|t| t.id == id) {
            task.cancel.cancel();
        }
        cx.notify();
    }

    fn clear_finished(&mut self, cx: &mut Context<Self>) {
        self.tasks.retain(|t| !t.finished);
        cx.notify();
    }

    // ---------- 登录 ----------

    fn open_login(&mut self, site: Site, cx: &mut Context<Self>) {
        self.login_site = Some(site);
        self.qr = None;
        self.qr_error = None;
        self.login_message = None;
        cx.notify();
    }

    fn close_login(&mut self, cx: &mut Context<Self>) {
        self.login_site = None;
        self.qr = None;
        self.qr_error = None;
        self.login_message = None;
        self.refresh_accounts(cx);
    }

    fn start_qr_login(&mut self, cx: &mut Context<Self>) {
        self.qr = None;
        self.qr_error = None;
        cx.notify();

        let (tx, rx) = oneshot::channel();
        self.runtime.spawn(async move {
            let result = match vd_native::bilibili::client() {
                Ok(client) => vd_native::bilibili::qr_generate(&client).await,
                Err(err) => Err(err),
            };
            let _ = tx.send(result);
        });

        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let session = match result {
                Ok(session) => session,
                Err(err) => {
                    this.update(cx, |app, cx| {
                        app.qr_error = Some(err.to_string());
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };

            let matrix = qr::encode(&session.url);
            let key = session.key.clone();
            this.update(cx, |app, cx| {
                app.qr = Some(QrState {
                    matrix,
                    status: "请用 B 站手机客户端扫描二维码".into(),
                });
                cx.notify();
            })
            .ok();

            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(2))
                    .await;

                let runtime = match this.update(cx, |app, _| app.runtime.clone()) {
                    Ok(runtime) => runtime,
                    Err(_) => break,
                };

                let (tx, rx) = oneshot::channel();
                let poll_key = key.clone();
                runtime.spawn(async move {
                    let result = match vd_native::bilibili::client() {
                        Ok(client) => vd_native::bilibili::qr_poll(&client, &poll_key).await,
                        Err(err) => Err(err),
                    };
                    let _ = tx.send(result);
                });

                let Ok(result) = rx.await else {
                    break;
                };
                let stop = this
                    .update(cx, |app, cx| app.apply_qr_status(result, cx))
                    .unwrap_or(true);
                if stop {
                    break;
                }
            }
        })
        .detach();
    }

    /// 处理扫码状态。返回 true 表示轮询可以停止。
    fn apply_qr_status(
        &mut self,
        result: VdResult<vd_native::bilibili::QrStatus>,
        cx: &mut Context<Self>,
    ) -> bool {
        let status = match result {
            Ok(status) => status,
            Err(err) => {
                self.qr_error = Some(err.to_string());
                cx.notify();
                return true;
            }
        };

        match status {
            vd_native::bilibili::QrStatus::Waiting => {
                if let Some(qr) = self.qr.as_mut() {
                    qr.status = "等待扫码…".into();
                }
                cx.notify();
                false
            }
            vd_native::bilibili::QrStatus::Scanned => {
                if let Some(qr) = self.qr.as_mut() {
                    qr.status = "已扫码，请在手机上确认登录".into();
                }
                cx.notify();
                false
            }
            vd_native::bilibili::QrStatus::Expired => {
                if let Some(qr) = self.qr.as_mut() {
                    qr.status = "二维码已过期，请点击「刷新二维码」".into();
                }
                cx.notify();
                true
            }
            vd_native::bilibili::QrStatus::Failed(message) => {
                self.qr_error = Some(message);
                cx.notify();
                true
            }
            vd_native::bilibili::QrStatus::Confirmed { cookies } => {
                let creds = Credentials {
                    site: Site::Bilibili.key().to_string(),
                    cookies,
                    user_agent: Some(http::DESKTOP_UA.to_string()),
                    label: None,
                    obtained_at: Some(now_secs()),
                };

                match CredentialStore::new().save(&creds) {
                    Ok(()) => {
                        self.login_message = Some("登录成功，正在校验账号信息…".into());
                        self.qr = None;
                        self.refresh_accounts(cx);

                        // 异步查昵称，查到后补写进凭据。
                        let (tx, rx) = oneshot::channel();
                        let verify = creds.clone();
                        self.runtime.spawn(async move {
                            let label = match vd_native::bilibili::client() {
                                Ok(client) => vd_native::bilibili::account(&client, &verify)
                                    .await
                                    .ok()
                                    .map(|account| {
                                        if account.vip {
                                            format!("{}（大会员）", account.name)
                                        } else {
                                            account.name
                                        }
                                    }),
                                Err(_) => None,
                            };
                            let _ = tx.send((verify, label));
                        });

                        cx.spawn(async move |this, cx| {
                            let Ok((mut creds, label)) = rx.await else {
                                return;
                            };
                            if let Some(label) = label {
                                creds.label = Some(label);
                                let _ = CredentialStore::new().save(&creds);
                            }
                            this.update(cx, |app, cx| {
                                app.login_message = Some(format!(
                                    "登录成功：{}",
                                    creds.label.clone().unwrap_or_else(|| "B 站账号".into())
                                ));
                                app.refresh_accounts(cx);
                            })
                            .ok();
                        })
                        .detach();
                    }
                    Err(err) => self.qr_error = Some(err.to_string()),
                }
                cx.notify();
                true
            }
        }
    }

    fn save_manual_cookie(&mut self, cx: &mut Context<Self>) {
        let Some(site) = self.login_site.clone() else {
            return;
        };
        let raw = self.cookie_input.read(cx).content().trim().to_string();
        let creds = Credentials::from_cookie_string(site.key(), &raw);
        if creds.is_empty() {
            self.qr_error = Some("没有解析出有效的 Cookie，请检查粘贴内容".into());
            cx.notify();
            return;
        }

        match CredentialStore::new().save(&creds) {
            Ok(()) => {
                self.login_message = Some(format!(
                    "已保存 {} 的 {} 项 Cookie",
                    site.display(),
                    creds.cookies.len()
                ));
                self.qr_error = None;
                self.refresh_accounts(cx);
            }
            Err(err) => self.qr_error = Some(err.to_string()),
        }
        cx.notify();
    }

    fn logout(&mut self, site: Site, cx: &mut Context<Self>) {
        let _ = CredentialStore::new().clear(site.key());
        self.login_message = Some(format!("已退出 {}", site.display()));
        self.refresh_accounts(cx);
    }

    fn open_web_login(&mut self, cx: &mut Context<Self>) {
        let Some(site) = self.login_site.clone() else {
            return;
        };
        let app = cx.entity();
        let title_site = site.clone();
        let bounds = gpui::Bounds::centered(None, size(px(1100.), px(760.)), cx);

        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some(format!("{} 登录", title_site.display()).into()),
                    ..Default::default()
                }),
                is_resizable: false,
                ..Default::default()
            },
            move |window, cx| {
                let done_site = site.clone();
                cx.new(|cx| {
                    WebLoginView::new(
                        done_site,
                        window,
                        cx,
                        Box::new(move |_creds, cx| {
                            app.update(cx, |app, cx| {
                                app.login_message = Some("网页登录成功，凭据已保存".into());
                                app.refresh_accounts(cx);
                            });
                        }),
                    )
                })
            },
        )
        .detach_and_log_err(cx);
    }

    // ---------- 渲染 ----------

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut chips = div().flex().items_center().gap_2();
        for (site, label) in &self.accounts {
            let site_for_click = site.clone();
            let logged_in = label.is_some();
            chips = chips.child(
                div()
                    .px(px(10.))
                    .py(px(5.))
                    .rounded_md()
                    .bg(if logged_in {
                        theme::accent_soft()
                    } else {
                        theme::chip()
                    })
                    .text_size(px(12.))
                    .text_color(if logged_in {
                        theme::accent()
                    } else {
                        theme::text_muted()
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::border()))
                    .child(format!(
                        "{}：{}",
                        site.display(),
                        label.clone().unwrap_or_else(|| "未登录".into())
                    ))
                    .on_mouse_up(MouseButton::Left, cx.listener(move |this, _event: &MouseUpEvent, _window, cx| {
                        this.open_login(site_for_click.clone(), cx);
                    })),
            );
        }

        div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(18.))
            .py(px(12.))
            .bg(theme::panel())
            .border_b_1()
            .border_color(theme::border())
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("视频下载器"),
            )
            .child(chips)
    }

    fn render_input_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut engine_chips = div().flex().items_center().gap_1();
        for choice in EngineChoice::ALL {
            let selected = self.engine_choice == choice;
            engine_chips = engine_chips.child(
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .rounded_md()
                    .text_size(px(12.))
                    .cursor_pointer()
                    .bg(if selected {
                        theme::accent()
                    } else {
                        theme::chip()
                    })
                    .text_color(if selected {
                        gpui::white()
                    } else {
                        theme::text()
                    })
                    .hover(|style| {
                        if selected {
                            style.bg(theme::accent_hover())
                        } else {
                            style.bg(theme::border())
                        }
                    })
                    .child(choice.label())
                    .on_mouse_up(MouseButton::Left, cx.listener(move |this, _event: &MouseUpEvent, _window, cx| {
                        this.engine_choice = choice;
                        cx.notify();
                    })),
            );
        }

        div()
            .flex()
            .items_center()
            .gap_2()
            .px(px(18.))
            .py(px(12.))
            .child(div().flex_1().child(self.url_input.clone()))
            .child(engine_chips)
            .child(
                div()
                    .px(px(18.))
                    .py(px(8.))
                    .rounded_md()
                    .bg(if self.probing {
                        theme::chip()
                    } else {
                        theme::accent()
                    })
                    .text_color(if self.probing {
                        theme::text_muted()
                    } else {
                        gpui::white()
                    })
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::accent_hover()))
                    .child(if self.probing { "解析中…" } else { "解析" })
                    .on_mouse_up(MouseButton::Left, cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                        this.start_probe(cx);
                    })),
            )
    }

    fn render_banner(&self) -> impl IntoElement {
        let mut banner = div();
        if let Some(error) = &self.probe_error {
            banner = banner.child(
                div()
                    .mx(px(18.))
                    .mb(px(8.))
                    .px(px(12.))
                    .py(px(8.))
                    .rounded_md()
                    .bg(theme::danger_soft())
                    .text_color(theme::danger())
                    .text_size(px(13.))
                    .child(error.clone()),
            );
        }
        if let Some(info) = &self.info {
            for warning in &info.warnings {
                banner = banner.child(
                    div()
                        .mx(px(18.))
                        .mb(px(8.))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded_md()
                        .bg(theme::warning_soft())
                        .text_color(theme::warning())
                        .text_size(px(13.))
                        .child(warning.clone()),
                );
            }
        }
        banner
    }

    fn render_video_card(&self) -> impl IntoElement {
        let Some(info) = &self.info else {
            return div()
                .w(px(320.))
                .p(px(16.))
                .bg(theme::panel())
                .rounded_lg()
                .border_1()
                .border_color(theme::border())
                .text_size(px(13.))
                .text_color(theme::text_muted())
                .child("粘贴链接后点击「解析」，这里会显示视频信息。");
        };

        let mut card = div()
            .w(px(320.))
            .p(px(14.))
            .flex()
            .flex_col()
            .gap_2()
            .bg(theme::panel())
            .rounded_lg()
            .border_1()
            .border_color(theme::border());

        if let Some(cover) = &self.cover_path {
            card = card.child(
                img(cover.clone())
                    .w(px(292.))
                    .h(px(164.))
                    .object_fit(ObjectFit::Cover)
                    .rounded_md(),
            );
        }

        card = card
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .line_height(px(20.))
                    .child(info.title.clone()),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::text_muted())
                    .child(format!(
                        "{} · {} · {}",
                        info.site.display(),
                        info.author.clone().unwrap_or_else(|| "未知作者".into()),
                        info.duration
                            .map(human_duration)
                            .unwrap_or_else(|| "时长未知".into())
                    )),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::text_muted())
                    .child(format!("解析引擎：{}", info.engine)),
            );

        card
    }

    fn render_format_row(
        &self,
        format: &MediaFormat,
        selected: bool,
        cx: &mut Context<Self>,
        is_video: bool,
    ) -> impl IntoElement {
        let id = format.id.clone();
        let locked = format.needs_login && format.url.is_none();

        let indicator = div()
            .w(px(14.))
            .h(px(14.))
            .rounded_full()
            .border_1()
            .border_color(if selected {
                theme::accent()
            } else {
                theme::border()
            })
            .bg(if selected {
                theme::accent()
            } else {
                gpui::transparent_black()
            });

        let mut row = div()
            .flex()
            .items_center()
            .gap_2()
            .px(px(10.))
            .py(px(7.))
            .rounded_md()
            .cursor_pointer()
            .bg(if selected {
                theme::accent_soft()
            } else {
                gpui::transparent_black()
            })
            .hover(|style| style.bg(theme::chip()))
            .child(indicator)
            .child(
                div()
                    .flex_1()
                    .text_size(px(13.))
                    .text_color(if locked {
                        theme::text_muted()
                    } else {
                        theme::text()
                    })
                    .child(format.label.clone()),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::text_muted())
                    .child(format.size_text()),
            );

        if let Some(note) = &format.note {
            row = row.child(
                div()
                    .text_size(px(11.))
                    .text_color(theme::warning())
                    .child(note.clone()),
            );
        }

        row.on_mouse_up(MouseButton::Left, cx.listener(move |this, _event: &MouseUpEvent, _window, cx| {
            if locked {
                let site = this
                    .info
                    .as_ref()
                    .map(|info| info.site.clone())
                    .unwrap_or(Site::Bilibili);
                this.open_login(site, cx);
                return;
            }
            if is_video {
                this.video_id = Some(id.clone());
            } else {
                this.audio_id = Some(id.clone());
            }
            cx.notify();
        }))
    }

    fn render_options(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(info) = &self.info else {
            return div().flex_1();
        };

        let mut panel = div()
            .flex_1()
            .flex()
            .flex_col()
            .gap_3()
            .p(px(14.))
            .bg(theme::panel())
            .rounded_lg()
            .border_1()
            .border_color(theme::border());

        // 模式
        let mut modes = div().flex().items_center().gap_1();
        for mode in DownloadMode::ALL {
            let selected = self.mode == mode;
            modes = modes.child(
                div()
                    .px(px(12.))
                    .py(px(6.))
                    .rounded_md()
                    .text_size(px(13.))
                    .cursor_pointer()
                    .bg(if selected {
                        theme::accent()
                    } else {
                        theme::chip()
                    })
                    .text_color(if selected {
                        gpui::white()
                    } else {
                        theme::text()
                    })
                    .hover(|style| style.bg(theme::border()))
                    .child(mode.label())
                    .on_mouse_up(MouseButton::Left, cx.listener(move |this, _event: &MouseUpEvent, _window, cx| {
                        this.mode = mode;
                        cx.notify();
                    })),
            );
        }
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(px(64.))
                        .text_size(px(13.))
                        .text_color(theme::text_muted())
                        .child("下载内容"),
                )
                .child(modes),
        );

        // 视频清晰度
        if self.mode != DownloadMode::AudioOnly {
            let mut list = div().flex().flex_col().gap_1();
            for format in info.video_formats() {
                let selected = self.video_id.as_deref() == Some(format.id.as_str());
                list = list.child(self.render_format_row(format, selected, cx, true));
            }
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(theme::text_muted())
                            .child("视频清晰度"),
                    )
                    .child(div().id("video-format-list").max_h(px(220.)).overflow_y_scroll().child(list)),
            );
        }

        // 音频
        if self.mode != DownloadMode::VideoOnly && !info.audio_formats().is_empty() {
            let mut list = div().flex().flex_col().gap_1();
            for format in info.audio_formats() {
                let selected = self.audio_id.as_deref() == Some(format.id.as_str());
                list = list.child(self.render_format_row(format, selected, cx, false));
            }
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(theme::text_muted())
                            .child("音频"),
                    )
                    .child(div().id("audio-format-list").max_h(px(140.)).overflow_y_scroll().child(list)),
            );
        }

        // 容器格式
        if self.mode != DownloadMode::AudioOnly {
            let mut containers = div().flex().items_center().gap_1();
            for container in Container::all() {
                let selected = self.container == container;
                containers = containers.child(
                    div()
                        .px(px(12.))
                        .py(px(6.))
                        .rounded_md()
                        .text_size(px(13.))
                        .cursor_pointer()
                        .bg(if selected {
                            theme::accent()
                        } else {
                            theme::chip()
                        })
                        .text_color(if selected {
                            gpui::white()
                        } else {
                            theme::text()
                        })
                        .hover(|style| style.bg(theme::border()))
                        .child(container.label())
                        .on_mouse_up(MouseButton::Left, cx.listener(move |this, _event: &MouseUpEvent, _window, cx| {
                            this.container = container;
                            cx.notify();
                        })),
                );
            }
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(64.))
                            .text_size(px(13.))
                            .text_color(theme::text_muted())
                            .child("容器"),
                    )
                    .child(containers),
            );

            // MOV 封装器不接受 AV1，下载时会自动重编码，这里提前告知。
            if self.container == Container::Mov
                && self
                    .video_id
                    .as_deref()
                    .and_then(|id| info.formats.iter().find(|f| f.id == id))
                    .is_some_and(is_av1)
            {
                panel = panel.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::warning())
                        .child("提示：MOV 容器不支持 AV1，下载时会自动重编码为 H.264，耗时更长、体积更大。"),
                );
            }
        }

        // 并发线程数
        {
            let mut chips = div().flex().items_center().gap_1();
            for threads in [1usize, 4, 8, 16] {
                let selected = self.threads == threads;
                chips = chips.child(
                    div()
                        .px(px(12.))
                        .py(px(6.))
                        .rounded_md()
                        .text_size(px(13.))
                        .cursor_pointer()
                        .bg(if selected {
                            theme::accent()
                        } else {
                            theme::chip()
                        })
                        .text_color(if selected {
                            gpui::white()
                        } else {
                            theme::text()
                        })
                        .hover(|style| style.bg(theme::border()))
                        .child(format!("{threads} 线程"))
                        .on_mouse_up(MouseButton::Left, cx.listener(move |this, _event: &MouseUpEvent, _window, cx| {
                            this.threads = threads;
                            cx.notify();
                        })),
                );
            }
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(64.))
                            .text_size(px(13.))
                            .text_color(theme::text_muted())
                            .child("线程"),
                    )
                    .child(chips)
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::text_muted())
                            .child("多线程分段下载，中断后自动续传"),
                    ),
            );
        }

        // 音视频分离时的合成选项
        if self.mode == DownloadMode::Both && info.has_split_streams() {
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(64.))
                            .text_size(px(13.))
                            .text_color(theme::text_muted())
                            .child("合成"),
                    )
                    .child(
                        div()
                            .px(px(12.))
                            .py(px(6.))
                            .rounded_md()
                            .text_size(px(13.))
                            .cursor_pointer()
                            .bg(if self.mux {
                                theme::accent_soft()
                            } else {
                                theme::chip()
                            })
                            .text_color(if self.mux {
                                theme::accent()
                            } else {
                                theme::text()
                            })
                            .hover(|style| style.bg(theme::border()))
                            .child(if self.mux {
                                "合成一个文件"
                            } else {
                                "分别保存两个文件"
                            })
                            .on_mouse_up(MouseButton::Left, cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                                this.mux = !this.mux;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::text_muted())
                            .child("该视频音频与画面分离，可选择是否合并"),
                    ),
            );
        }

        // 音频输出格式
        if self.mode == DownloadMode::AudioOnly
            || (self.mode == DownloadMode::Both && !self.mux)
        {
            let mut outputs = div().flex().items_center().gap_1();
            for output in AudioOutput::all() {
                let selected = self.audio_output == output;
                outputs = outputs.child(
                    div()
                        .px(px(12.))
                        .py(px(6.))
                        .rounded_md()
                        .text_size(px(13.))
                        .cursor_pointer()
                        .bg(if selected {
                            theme::accent()
                        } else {
                            theme::chip()
                        })
                        .text_color(if selected {
                            gpui::white()
                        } else {
                            theme::text()
                        })
                        .hover(|style| style.bg(theme::border()))
                        .child(output.label())
                        .on_mouse_up(MouseButton::Left, cx.listener(move |this, _event: &MouseUpEvent, _window, cx| {
                            this.audio_output = output;
                            cx.notify();
                        })),
                );
            }
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .w(px(64.))
                            .text_size(px(13.))
                            .text_color(theme::text_muted())
                            .child("音频格式"),
                    )
                    .child(outputs),
            );
        }

        // 输出目录
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(px(64.))
                        .text_size(px(13.))
                        .text_color(theme::text_muted())
                        .child("保存到"),
                )
                .child(div().flex_1().child(self.dir_input.clone()))
                .child(
                    div()
                        .px(px(12.))
                        .py(px(7.))
                        .rounded_md()
                        .bg(theme::chip())
                        .text_size(px(12.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::border()))
                        .child("打开")
                        .on_mouse_up(MouseButton::Left, cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                            let dir = PathBuf::from(this.dir_input.read(cx).content().trim());
                            let dir = if dir.as_os_str().is_empty() {
                                paths::default_download_dir()
                            } else {
                                dir
                            };
                            cx.open_with_system(&dir);
                        })),
                ),
        );

        // 开始下载
        panel = panel.child(
            div().flex().justify_end().child(
                div()
                    .px(px(22.))
                    .py(px(9.))
                    .rounded_md()
                    .bg(theme::accent())
                    .text_color(gpui::white())
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::accent_hover()))
                    .child("开始下载")
                    .on_mouse_up(MouseButton::Left, cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                        this.start_download(cx);
                    })),
            ),
        );

        panel
    }

    fn render_task_row(&self, task: &TaskItem, cx: &mut Context<Self>) -> impl IntoElement {
        let fraction = task.progress.fraction.unwrap_or(0.0).clamp(0.0, 1.0);
        let id = task.id;

        let detail = if let Some(error) = &task.error {
            format!("失败：{error}")
        } else if task.finished {
            task.outputs
                .first()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|| task.progress.message.clone())
        } else {
            let mut text = task.progress.message.clone();
            if task.progress.speed_bps > 0.0 {
                text.push_str(&format!(" · {}", human_speed(task.progress.speed_bps)));
            }
            if let (Some(total), Some(_)) = (task.progress.total, task.progress.fraction) {
                text.push_str(&format!(
                    " · {} / {}",
                    human_size(task.progress.downloaded),
                    human_size(total)
                ));
            }
            if let Some(eta) = task.progress.eta_secs {
                text.push_str(&format!(" · 剩余 {}", human_duration(eta)));
            }
            text
        };

        let mut row = div()
            .flex()
            .flex_col()
            .gap_1()
            .px(px(12.))
            .py(px(9.))
            .bg(theme::panel())
            .rounded_md()
            .border_1()
            .border_color(theme::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(task.title.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(match task.progress.stage {
                                Stage::Done => theme::success(),
                                Stage::Failed => theme::danger(),
                                Stage::Cancelled => theme::text_muted(),
                                _ => theme::text_muted(),
                            })
                            .child(task.progress.stage.label()),
                    ),
            )
            .child(
                div()
                    .h(px(5.))
                    .w_full()
                    .bg(theme::chip())
                    .rounded_full()
                    .child(
                        div()
                            .h_full()
                            .w(relative(fraction as f32))
                            .bg(match task.progress.stage {
                                Stage::Failed => theme::danger(),
                                Stage::Done => theme::success(),
                                _ => theme::accent(),
                            })
                            .rounded_full(),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(if task.error.is_some() {
                                theme::danger()
                            } else {
                                theme::text_muted()
                            })
                            .child(detail),
                    ),
            );

        if !task.finished {
            row = row.child(
                div().flex().justify_end().child(
                    div()
                        .px(px(10.))
                        .py(px(4.))
                        .rounded_md()
                        .bg(theme::chip())
                        .text_size(px(12.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::border()))
                        .child("取消")
                        .on_mouse_up(MouseButton::Left, cx.listener(move |this, _event: &MouseUpEvent, _window, cx| {
                            this.cancel_task(id, cx);
                        })),
                ),
            );
        } else if !task.outputs.is_empty() {
            let target = task.outputs[0].clone();
            row = row.child(
                div().flex().justify_end().child(
                    div()
                        .px(px(10.))
                        .py(px(4.))
                        .rounded_md()
                        .bg(theme::chip())
                        .text_size(px(12.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::border()))
                        .child("打开所在文件夹")
                        .on_mouse_up(MouseButton::Left, cx.listener(move |_this, _event: &MouseUpEvent, _window, cx| {
                            let folder = target
                                .parent()
                                .map(|p| p.to_path_buf())
                                .unwrap_or_else(|| target.clone());
                            cx.reveal_path(&folder);
                        })),
                ),
            );
        }

        row
    }

    fn render_tasks(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = div().flex().flex_col().gap_2();
        for task in &self.tasks {
            list = list.child(self.render_task_row(task, cx));
        }

        let mut header = div()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("下载任务（{}）", self.tasks.len())),
            );

        if self.tasks.iter().any(|t| t.finished) {
            header = header.child(
                div()
                    .px(px(10.))
                    .py(px(4.))
                    .rounded_md()
                    .bg(theme::chip())
                    .text_size(px(12.))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme::border()))
                    .child("清除已完成")
                    .on_mouse_up(MouseButton::Left, cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                        this.clear_finished(cx);
                    })),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap_2()
            .px(px(18.))
            .py(px(10.))
            .child(header)
            .child(div().id("task-list").max_h(px(210.)).overflow_y_scroll().child(list))
    }

    fn render_qr(&self) -> impl IntoElement {
        let Some(state) = &self.qr else {
            return div();
        };

        let mut grid = div().flex().flex_col();
        if let Some(matrix) = &state.matrix {
            let cell = px((220.0 / matrix.width as f32).floor().max(2.0));
            for y in 0..matrix.width {
                let mut row = div().flex();
                for x in 0..matrix.width {
                    row = row.child(
                        div()
                            .w(cell)
                            .h(cell)
                            .bg(if matrix.is_dark(x, y) {
                                gpui::black()
                            } else {
                                gpui::white()
                            }),
                    );
                }
                grid = grid.child(row);
            }
        }

        div()
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .child(div().p(px(8.)).bg(gpui::white()).border_1().border_color(theme::border()).child(grid))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::text_muted())
                    .child(state.status.clone()),
            )
    }

    fn render_login_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let site = self.login_site.clone().unwrap_or(Site::Bilibili);
        let is_bilibili = site == Site::Bilibili;

        let mut body = div()
            .flex()
            .flex_col()
            .gap_3()
            .p(px(18.))
            .max_w(px(760.))
            .bg(theme::panel())
            .rounded_lg()
            .border_1()
            .border_color(theme::border());

        body = body.child(
            div()
                .text_size(px(16.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(format!("{} 登录", site.display())),
        );

        if let Some(message) = &self.login_message {
            body = body.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded_md()
                    .bg(theme::accent_soft())
                    .text_color(theme::accent())
                    .text_size(px(13.))
                    .child(message.clone()),
            );
        }

        if let Some(error) = &self.qr_error {
            body = body.child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .rounded_md()
                    .bg(theme::danger_soft())
                    .text_color(theme::danger())
                    .text_size(px(13.))
                    .child(error.clone()),
            );
        }

        // 方式一：内置网页登录
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .child("方式一：内置网页登录"),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::text_muted())
                        .child("打开内置浏览器窗口完成登录，登录成功后自动保存凭据。"),
                )
                .child(
                    div()
                        .self_start()
                        .px(px(14.))
                        .py(px(7.))
                        .rounded_md()
                        .bg(theme::accent())
                        .text_color(gpui::white())
                        .text_size(px(13.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::accent_hover()))
                        .child("打开登录窗口")
                        .on_mouse_up(MouseButton::Left, cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                            this.open_web_login(cx);
                        })),
                ),
        );

        // 方式二：B 站扫码
        if is_bilibili {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .child("方式二：手机扫码登录"),
                    )
                    .child(
                        div()
                            .self_start()
                            .px(px(14.))
                            .py(px(7.))
                            .rounded_md()
                            .bg(theme::chip())
                            .text_size(px(13.))
                            .cursor_pointer()
                            .hover(|style| style.bg(theme::border()))
                            .child(if self.qr.is_some() {
                                "刷新二维码"
                            } else {
                                "获取二维码"
                            })
                            .on_mouse_up(MouseButton::Left, cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                                this.start_qr_login(cx);
                            })),
                    )
                    .child(self.render_qr()),
            );
        }

        // 方式三：手动粘贴 Cookie
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .child("方式三：粘贴 Cookie"),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme::text_muted())
                        .child("在浏览器登录后，从开发者工具复制整条 Cookie 粘贴到这里。"),
                )
                .child(self.cookie_input.clone())
                .child(
                    div()
                        .self_start()
                        .px(px(14.))
                        .py(px(7.))
                        .rounded_md()
                        .bg(theme::chip())
                        .text_size(px(13.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::border()))
                        .child("保存 Cookie")
                        .on_mouse_up(MouseButton::Left, cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                            this.save_manual_cookie(cx);
                        })),
                ),
        );

        // 底部操作
        body = body.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .pt(px(6.))
                .child(
                    div()
                        .px(px(14.))
                        .py(px(7.))
                        .rounded_md()
                        .bg(theme::chip())
                        .text_size(px(13.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::border()))
                        .child("退出登录")
                        .on_mouse_up(MouseButton::Left, cx.listener(move |this, _event: &MouseUpEvent, _window, cx| {
                            this.logout(site.clone(), cx);
                        })),
                )
                .child(
                    div()
                        .px(px(18.))
                        .py(px(7.))
                        .rounded_md()
                        .bg(theme::accent())
                        .text_color(gpui::white())
                        .text_size(px(13.))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::accent_hover()))
                        .child("返回")
                        .on_mouse_up(MouseButton::Left, cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                            this.close_login(cx);
                        })),
                ),
        );

        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .pt(px(40.))
            .bg(theme::bg())
            .child(body)
    }
}

impl Render for AppView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.login_site.is_some() {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .bg(theme::bg())
                .text_color(theme::text())
                .child(self.render_header(cx))
                .child(self.render_login_panel(cx));
        }

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::bg())
            .text_color(theme::text())
            .child(self.render_header(cx))
            .child(self.render_input_row(cx))
            .child(self.render_banner())
            .child(
                div()
                    .flex()
                    .gap_3()
                    .px(px(18.))
                    .pb(px(10.))
                    .flex_1()
                    .min_h_0()
                    .child(self.render_video_card())
                    .child(self.render_options(cx)),
            )
            .child(self.render_tasks(cx))
    }
}

/// 按引擎选择解析；自动模式下自研引擎失败会回退到 yt-dlp。
pub async fn probe_with(
    choice: EngineChoice,
    url: &str,
    creds: Option<&Credentials>,
) -> VdResult<(MediaInfo, Option<PathBuf>)> {
    let mut info = match choice {
        EngineChoice::Native => {
            let engine = NativeEngine::new()?;
            engine.probe(url, creds).await?
        }
        EngineChoice::YtDlp => {
            let engine = YtDlpEngine::new()?;
            engine.probe(url, creds).await?
        }
        EngineChoice::Auto => {
            let native = NativeEngine::new()?;
            if native.supports(url) {
                match native.probe(url, creds).await {
                    Ok(info) => info,
                    Err(err) if err.is_auth_required() => return Err(err),
                    Err(err) => {
                        let engine = YtDlpEngine::new()?;
                        let mut info = engine.probe(url, creds).await.map_err(|fallback| {
                            VdError::other(format!(
                                "自研引擎失败（{err}），yt-dlp 也失败（{fallback}）"
                            ))
                        })?;
                        info.warnings
                            .push(format!("自研引擎解析失败，已回退到 yt-dlp：{err}"));
                        info
                    }
                }
            } else {
                let engine = YtDlpEngine::new()?;
                engine.probe(url, creds).await?
            }
        }
    };

    let cover = match info.cover.clone() {
        Some(url) => fetch_cover(&url, &info.site).await,
        None => None,
    };
    info.cover = cover.as_ref().map(|p| p.to_string_lossy().to_string());

    Ok((info, cover))
}

/// 把封面图缓存到本地，界面用本地路径渲染。
async fn fetch_cover(url: &str, site: &Site) -> Option<PathBuf> {
    let dir = paths::cache_dir().join("covers");
    paths::ensure_dir(&dir).ok()?;

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    use std::hash::{Hash, Hasher};
    url.hash(&mut hasher);
    let ext = url
        .rsplit('.')
        .next()
        .filter(|e| matches!(*e, "jpg" | "jpeg" | "png" | "webp"))
        .unwrap_or("jpg");
    let path = dir.join(format!("{:016x}.{ext}", hasher.finish()));
    if path.exists() {
        return Some(path);
    }

    let client = http::client();
    let response = client
        .get(url)
        .header("Referer", format!("https://{}/", site.cookie_domain().trim_start_matches('.')))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    std::fs::write(&path, &bytes).ok()?;
    Some(path)
}

/// 取当前选择里第一个需要校验的格式。
fn selected_format<'a>(info: &'a MediaInfo, selection: &Selection) -> Option<&'a MediaFormat> {
    match selection {
        Selection::VideoAndAudio { video, .. } | Selection::VideoOnly { video } => {
            info.find(video)
        }
        Selection::AudioOnly { audio } => info.find(audio),
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 判断某个格式的视频编码是否为 AV1（各来源写法不同：av01.0.05M.08 / av1 / AV1）。
fn is_av1(format: &MediaFormat) -> bool {
    format
        .vcodec
        .as_deref()
        .map(|codec| {
            let codec = codec.to_ascii_lowercase();
            codec.starts_with("av01") || codec.starts_with("av1")
        })
        .unwrap_or(false)
}
