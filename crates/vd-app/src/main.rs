//! 视频下载器入口。

mod app;
mod qr;
mod text_input;
mod theme;
mod webview;

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    App, AppContext, Bounds, KeyBinding, TaskExt, WindowBounds, WindowOptions, actions, px, size,
};
use gpui_platform::application;
use tokio::sync::mpsc::unbounded_channel;

use vd_core::auth::{CredentialStore, Credentials};
use vd_core::download::{CancelToken, DEFAULT_THREADS, MAX_THREADS};
use vd_core::engine::Downloader;
use vd_core::media::Ffmpeg;
use vd_core::model::{
    AudioOutput, Container, DownloadOptions, Selection, Site, human_size,
};
use vd_core::task::{self, TaskEvent, TaskRequest};
use vd_core::{VdError, paths};
use vd_native::NativeDownloader;
use vd_ytdlp::YtDlpDownloader;

use crate::app::{AppView, EngineChoice};
use crate::text_input::{
    Backspace, Copy, Cut, Delete, End, Home, Left, Paste, Right, SelectAll, SelectLeft,
    SelectRight, Submit,
};

actions!(app, [Quit]);

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // 命令行模式同样需要日志，否则下载诊断信息会被丢掉。
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    match args.get(1).map(String::as_str) {
        // 调试用：不开界面，直接把解析结果打成 JSON。
        Some("--probe") => {
            let url = args.get(2).cloned().unwrap_or_default();
            let engine = parse_engine(args.get(3).map(String::as_str));
            let use_creds = args.iter().any(|arg| arg == "--credentials");
            std::process::exit(cli_probe(&url, engine, use_creds));
        }
        // 无界面下载，便于脚本调用与排错。
        Some("--download") => {
            std::process::exit(cli_download(&args));
        }
        _ => {}
    }

    run_gui();
}

fn parse_engine(value: Option<&str>) -> EngineChoice {
    match value {
        Some("native") => EngineChoice::Native,
        Some("ytdlp") => EngineChoice::YtDlp,
        _ => EngineChoice::Auto,
    }
}

/// 读取已保存的站点凭据（`--credentials`）。
fn saved_credentials(url: &str) -> Option<Credentials> {
    let store = CredentialStore::new();
    // 顺手把历史凭据（钥匙串 / 明文文件）迁到本地加密存储。
    store.migrate();
    let site = Site::from_url(url);
    let creds = store.load(site.key());
    match &creds {
        Some(creds) => eprintln!("使用已保存的 {} 凭据：{}", site.display(), creds.summary()),
        None => eprintln!("没有 {} 的已保存凭据，按游客身份解析", site.display()),
    }
    creds
}

fn cli_probe(url: &str, engine: EngineChoice, use_creds: bool) -> i32 {
    if url.is_empty() {
        eprintln!("用法：video-download --probe <链接> [native|ytdlp] [--credentials]");
        return 2;
    }

    let creds = if use_creds {
        saved_credentials(url)
    } else {
        None
    };

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("无法创建运行时：{err}");
            return 1;
        }
    };

    runtime.block_on(async move {
        match app::probe_with(engine, url, creds.as_ref()).await {
            Ok((info, cover)) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&info).unwrap_or_else(|_| "{}".into())
                );
                if let Some(cover) = cover {
                    eprintln!("封面已缓存：{}", cover.display());
                }
                0
            }
            Err(err) => {
                eprintln!("解析失败：{err}");
                1
            }
        }
    })
}

/// `video-download --download <链接> [选项]`
///
/// 选项：
///   --engine native|ytdlp     解析引擎，默认自动
///   --mode both|video|audio   下载内容，默认 both
///   --container mp4|avi|mov   视频容器，默认 mp4
///   --audio mp3|m4a|wav|keep  音频输出格式，默认 keep
///   --no-mux                  音视频分开保存，不合成
///   --out <目录>              输出目录，默认系统下载目录
///   --credentials             使用已保存的站点登录凭据（钥匙串）
///   --threads <N>             并发下载线程数，默认 4（1~16）
fn cli_download(args: &[String]) -> i32 {
    let mut url = String::new();
    let mut engine = EngineChoice::Auto;
    let mut mode = "both".to_string();
    let mut container = Container::Mp4;
    let mut audio_output = AudioOutput::Keep;
    let mut mux = true;
    let mut use_creds = false;
    let mut threads = DEFAULT_THREADS;
    let mut out_dir: Option<PathBuf> = None;
    let mut video_format: Option<String> = None;
    let mut audio_format: Option<String> = None;

    let mut index = 2;
    while index < args.len() {
        let key = args[index].as_str();
        let value = args.get(index + 1).cloned();
        match key {
            "--credentials" => {
                use_creds = true;
                index += 1;
            }
            "--threads" => {
                threads = value
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(DEFAULT_THREADS)
                    .clamp(1, MAX_THREADS);
                index += 2;
            }
            "--engine" => {
                engine = parse_engine(value.as_deref());
                index += 2;
            }
            "--format" => {
                video_format = value;
                index += 2;
            }
            "--audio-format" => {
                audio_format = value;
                index += 2;
            }
            "--mode" => {
                mode = value.unwrap_or_else(|| "both".into());
                index += 2;
            }
            "--container" => {
                container = match value.as_deref() {
                    Some("avi") => Container::Avi,
                    Some("mov") => Container::Mov,
                    _ => Container::Mp4,
                };
                index += 2;
            }
            "--audio" => {
                audio_output = match value.as_deref() {
                    Some("mp3") => AudioOutput::Mp3,
                    Some("m4a") => AudioOutput::M4a,
                    Some("wav") => AudioOutput::Wav,
                    _ => AudioOutput::Keep,
                };
                index += 2;
            }
            "--out" => {
                out_dir = value.map(PathBuf::from);
                index += 2;
            }
            "--no-mux" => {
                mux = false;
                index += 1;
            }
            other if !other.starts_with("--") && url.is_empty() => {
                url = other.to_string();
                index += 1;
            }
            other => {
                eprintln!("未知参数：{other}");
                return 2;
            }
        }
    }

    if url.is_empty() {
        eprintln!("用法：video-download --download <链接> [--engine ...] [--mode both|video|audio]");
        return 2;
    }

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("无法创建运行时：{err}");
            return 1;
        }
    };

    let creds = if use_creds {
        saved_credentials(&url)
    } else {
        None
    };

    runtime.block_on(async move {
        let result: Result<Vec<PathBuf>, VdError> = async {
            let (info, _) = app::probe_with(engine, &url, creds.as_ref()).await?;
            eprintln!("标题：{}", info.title);

            let best_video = video_format.or_else(|| info.best_video().map(|f| f.id.clone()));
            let best_audio = audio_format.or_else(|| info.best_audio().map(|f| f.id.clone()));

            let selection = match mode.as_str() {
                "video" => Selection::VideoOnly {
                    video: best_video.ok_or(VdError::NoFormat)?,
                },
                "audio" => Selection::AudioOnly {
                    audio: best_audio.ok_or(VdError::NoFormat)?,
                },
                _ => Selection::VideoAndAudio {
                    video: best_video.ok_or(VdError::NoFormat)?,
                    audio: best_audio.ok_or(VdError::NoFormat)?,
                    mux,
                },
            };

            let downloader: Arc<dyn Downloader> = if info.engine == "ytdlp" {
                Arc::new(YtDlpDownloader::with_options(
                    &info.source_url,
                    creds.as_ref(),
                    threads,
                )?)
            } else {
                Arc::new(NativeDownloader::with_options(creds.clone(), threads))
            };

            let (events, mut rx) = unbounded_channel::<TaskEvent>();
            let printer = tokio::spawn(async move {
                while let Some(event) = rx.recv().await {
                    if let TaskEvent::Progress { progress, .. } = event {
                        let percent = progress
                            .fraction
                            .map(|f| format!("{:.1}%", f * 100.0))
                            .unwrap_or_else(|| "-".into());
                        let size = match progress.total {
                            Some(total) => format!(
                                "{} / {}",
                                human_size(progress.downloaded),
                                human_size(total)
                            ),
                            None => String::new(),
                        };
                        eprint!("\r{} {} {}   ", progress.message, percent, size);
                    }
                }
            });

            let request = TaskRequest {
                id: 1,
                info,
                options: DownloadOptions {
                    selection,
                    container,
                    audio_output,
                    output_dir: out_dir.unwrap_or_else(paths::default_download_dir),
                },
                downloader,
                ffmpeg: Ffmpeg::locate()?,
                cancel: CancelToken::new(),
                events,
            };

            let outputs = task::run(request).await?;
            printer.abort();
            eprintln!();
            for path in &outputs {
                println!("{}", path.display());
            }
            Ok(outputs)
        }
        .await;

        match result {
            Ok(_) => 0,
            Err(err) => {
                eprintln!("\n失败：{err}");
                1
            }
        }
    })
}

fn run_gui() {
    application().run(|cx: &mut App| {
        cx.bind_keys([
            KeyBinding::new("backspace", Backspace, None),
            KeyBinding::new("delete", Delete, None),
            KeyBinding::new("left", Left, None),
            KeyBinding::new("right", Right, None),
            KeyBinding::new("shift-left", SelectLeft, None),
            KeyBinding::new("shift-right", SelectRight, None),
            KeyBinding::new("home", Home, None),
            KeyBinding::new("end", End, None),
            KeyBinding::new("enter", Submit, None),
            KeyBinding::new("cmd-a", SelectAll, None),
            KeyBinding::new("cmd-c", Copy, None),
            KeyBinding::new("cmd-x", Cut, None),
            KeyBinding::new("cmd-v", Paste, None),
            KeyBinding::new("ctrl-a", SelectAll, None),
            KeyBinding::new("ctrl-c", Copy, None),
            KeyBinding::new("ctrl-x", Cut, None),
            KeyBinding::new("ctrl-v", Paste, None),
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("ctrl-q", Quit, None),
        ]);

        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());

        let bounds = Bounds::centered(None, size(px(1180.), px(820.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("视频下载器".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_window, cx| {
                let view = cx.new(|cx| AppView::new(cx));
                view.update(cx, |app, cx| app.bind_inputs(cx));
                view
            },
        )
        .detach_and_log_err(cx);

        cx.activate(true);
    });
}
