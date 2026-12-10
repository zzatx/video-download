# 视频下载器

基于 Rust + GPUI 的桌面视频下载客户端，支持 B站、抖音等站点的高清视频与音频下载。

- **双解析引擎**：自研解析（纯 Rust，B站 DASH 分轨 + WBI 签名、抖音多码率直链）与 yt-dlp sidecar（覆盖 1000+ 站点），自动模式下自研失败会回退到 yt-dlp。
- **下载内容**：音视频 / 仅视频 / 仅音频；音频可输出原始格式、MP3、M4A、WAV；站点没有独立音轨时自动从视频里提取。
- **容器**：MP4 / AVI / MOV；音视频分离时可选择是否合成。
- **多线程分段下载 + 断点续传**：按线程数切段并发，进度落盘，中断或强杀后重新下载会自动接着下。
- **超时策略**：连接或读取超时重试 6 次，仍然超时就停下并保留进度。
- **登录**：内置网页登录、手机扫码登录（B站）、手动粘贴 Cookie 三种方式。
- **凭据安全**：登录态用 AES-256-GCM 加密保存在本地，不写入系统钥匙串。
- **任务队列**：显示阶段、进度、速度、预计剩余时间，支持取消、打开文件、打开所在文件夹。

## 快速开始

### 环境要求

- **rustup stable ≥ 1.100**（gpui 0.3.0 的宏依赖较新的编译器 API；Homebrew 自带的 1.95 不够用）
- macOS 11+（目前主要在 macOS 上验证；Windows / Linux 由 CI 构建）
- 内置的 `yt-dlp` 与 `ffmpeg`，用脚本下载：

```bash
scripts/fetch-binaries.sh
```

### 启动界面

```bash
cargo run -p vd-app
```

### 命令行

不开界面也能解析和下载，便于脚本调用与排错：

```bash
# 只解析，输出 JSON
video-download --probe "https://www.bilibili.com/video/BV1xx411c7mD" [native|ytdlp] [--credentials]

# 下载
video-download --download "https://www.bilibili.com/video/BV1xx411c7mD" \
  --engine native --mode both --container mp4 --threads 8 --out ~/Downloads
```

| 选项 | 说明 |
| --- | --- |
| `--engine native\|ytdlp` | 解析引擎，默认自动 |
| `--mode both\|video\|audio` | 下载内容，默认 `both` |
| `--format <ID>` / `--audio-format <ID>` | 指定视频 / 音频格式 ID（不填取最优） |
| `--container mp4\|avi\|mov` | 视频容器，默认 `mp4` |
| `--audio mp3\|m4a\|wav\|keep` | 音频输出格式，默认 `keep` |
| `--no-mux` | 音视频分开保存，不合成 |
| `--threads <N>` | 并发线程数，1~16，默认 4 |
| `--credentials` | 使用已保存的站点登录凭据 |
| `--out <目录>` | 输出目录，默认系统下载目录 |

加 `RUST_LOG=info`（或 `debug`）可以看到解析与下载的详细日志。

## 打包

```bash
scripts/fetch-binaries.sh --target aarch64-apple-darwin   # 下载对应平台的内置程序
scripts/package.sh aarch64-apple-darwin macos-arm64        # 产出 dist/ 下的 .app 与 .zip
```

产物：

- macOS：`video-download-<名称>.app` + 同名 `.zip`（ad-hoc 签名；从 zip 解压后首次打开若被 Gatekeeper 拦，右键「打开」）
- Windows：`video-download-<名称>.zip`（内含 exe 与 `bin/`）
- Linux：`video-download-<名称>.tar.gz`

## 多端构建

`.github/workflows/build.yml` 在推送 `main`、提 PR 或手动触发时并行构建四个平台：macOS arm64、macOS x64、Windows x64、Linux x64，并把产物上传为 Artifacts；推送 `v*` tag 时自动发布到 Releases。

> Windows 的 release 包**必须在 Windows 上构建**：`gpui_renderer_d3d11` 的构建脚本要用 Windows SDK 自带的 `fxc.exe` 预编译着色器，在其它系统上交叉编译会失败。

## 目录结构

```
crates/
  vd-core/    模型、任务编排、下载（分段/续传）、ffmpeg 合成、凭据存储
  vd-native/  自研解析引擎（B站、抖音、WBI 签名）
  vd-ytdlp/   yt-dlp sidecar 引擎与下载器
  vd-app/     GPUI 界面与命令行入口
scripts/      下载内置程序、打包
```

## 凭据存储

登录态保存在 `~/Library/Application Support/video-download/credentials/`（Windows / Linux 为对应的应用数据目录）：

- `{站点}.enc`：AES-256-GCM 密文，权限 0600
- `.master.key`：随机生成的 32 字节主密钥，权限 0600

每个站点的密钥由「主密钥 + 随机盐 + 站点名」派生，站点名同时作为附加认证数据，因此把某个站点的文件改名成另一个站点也无法解密。早期版本写入系统钥匙串或明文文件的凭据，会在启动时自动迁移到加密存储并删除旧数据。

## 测试

```bash
cargo test --workspace
```

共 29 项通过；另有 1 项需要联网的扫码登录冒烟测试默认忽略，可用 `cargo test -p vd-native -- --ignored` 单独运行。

## 已知限制

- **yt-dlp 目前解析不了抖音**：上游要求实时生成的新鲜 Cookie，保存的登录凭据不满足。抖音链接请用自研引擎（自动模式会优先用它）。
- B站扫码登录的「手机确认后取 Cookie」环节尚未实测；内置网页登录与粘贴 Cookie 已验证可用。
- 打包产物未做公证（notarization），分发时需要用户手动放行。

## 许可

MIT
