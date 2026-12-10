use std::path::{Path, PathBuf};

/// 应用数据目录：存放凭据、缓存、配置。
pub fn app_data_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("video-download")
}

/// 缓存目录：封面图、临时文件。
pub fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("video-download")
}

/// 默认下载目录。
pub fn default_download_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 当前可执行文件所在目录。
pub fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

/// 可执行文件在当前平台上的文件名。
fn binary_file_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// 按优先级列出查找某个外部程序的候选路径。
///
/// 顺序：环境变量 → 可执行文件同级 bin → macOS .app 资源目录 → 开发期资源目录
/// → 应用数据目录 → 系统 PATH。
pub fn binary_candidates(name: &str) -> Vec<PathBuf> {
    let file = binary_file_name(name);
    let mut out = Vec::new();

    if let Ok(dir) = std::env::var("VD_BIN_DIR") {
        out.push(PathBuf::from(dir).join(&file));
    }

    if let Some(exe) = exe_dir() {
        out.push(exe.join("bin").join(&file));
        // macOS: Foo.app/Contents/MacOS/vd-app → Foo.app/Contents/Resources/bin
        out.push(exe.join("../Resources/bin").join(&file));
        // 开发期: target/debug/vd-app → <repo>/resources/bin/<target>
        out.push(exe.join("../../resources/bin").join(&file));
    }

    out.push(app_data_dir().join("bin").join(&file));

    if let Ok(path) = std::env::var("PATH") {
        let sep = if cfg!(windows) { ';' } else { ':' };
        for dir in path.split(sep).filter(|d| !d.is_empty()) {
            out.push(PathBuf::from(dir).join(&file));
        }
    }

    out
}

/// 找到外部程序（yt-dlp / ffmpeg / ffprobe）。
pub fn find_binary(name: &str) -> Option<PathBuf> {
    binary_candidates(name)
        .into_iter()
        .find(|candidate| candidate.is_file())
}

/// 找到外部程序，找不到时返回带排查提示的错误。
pub fn require_binary(name: &str) -> crate::Result<PathBuf> {
    find_binary(name).ok_or_else(|| {
        crate::VdError::MissingDependency(format!(
            "找不到 {name}。请运行 scripts/fetch-binaries.sh 下载内置版本，\
             或设置环境变量 VD_BIN_DIR 指向它所在目录，或安装到系统 PATH。"
        ))
    })
}

/// 确保目录存在。
pub fn ensure_dir(path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        std::fs::create_dir_all(path)?;
    }
    Ok(())
}
