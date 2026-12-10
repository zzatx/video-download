#!/usr/bin/env bash
# 下载应用内置的 yt-dlp 与 ffmpeg 到 resources/bin/。
#
# 用法：
#   scripts/fetch-binaries.sh                      # 按当前平台下载
#   scripts/fetch-binaries.sh --target <triple>    # 按 Rust target triple 下载（CI 用）
#
# 支持的 triple：
#   aarch64-apple-darwin / x86_64-apple-darwin
#   x86_64-unknown-linux-gnu / aarch64-unknown-linux-gnu
#   x86_64-pc-windows-msvc

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="$ROOT/resources/bin"

TARGET="${VD_TARGET:-}"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --target)
      TARGET="$2"
      shift 2
      ;;
    *)
      echo "未知参数：$1" >&2
      exit 1
      ;;
  esac
done

if [[ -z "$TARGET" ]]; then
  TARGET="$(rustc -vV | awk '/^host: /{print $2}')"
fi

case "$TARGET" in
  aarch64-apple-darwin)      FFMPEG_PLATFORM="darwin-arm64";  YTDLP_ASSET="yt-dlp_macos" ;;
  x86_64-apple-darwin)       FFMPEG_PLATFORM="darwin-x64";    YTDLP_ASSET="yt-dlp_macos" ;;
  x86_64-unknown-linux-gnu)  FFMPEG_PLATFORM="linux-x64";     YTDLP_ASSET="yt-dlp_linux" ;;
  aarch64-unknown-linux-gnu) FFMPEG_PLATFORM="linux-arm64";   YTDLP_ASSET="yt-dlp_linux_aarch64" ;;
  x86_64-pc-windows-msvc)    FFMPEG_PLATFORM="win32-x64";     YTDLP_ASSET="yt-dlp.exe" ;;
  *)
    echo "不支持的 target：$TARGET" >&2
    exit 1
    ;;
esac

case "$TARGET" in
  *windows*) EXE_SUFFIX=".exe" ;;
  *)         EXE_SUFFIX="" ;;
esac

mkdir -p "$OUT_DIR"

YTDLP_URL="https://github.com/yt-dlp/yt-dlp/releases/latest/download/$YTDLP_ASSET"
FFMPEG_URL="https://github.com/eugeneware/ffmpeg-static/releases/latest/download/ffmpeg-$FFMPEG_PLATFORM"

echo "target      : $TARGET"
echo "输出目录    : $OUT_DIR"

echo "==> 下载 yt-dlp"
curl -fL --retry 3 --progress-bar -o "$OUT_DIR/yt-dlp$EXE_SUFFIX" "$YTDLP_URL"
chmod +x "$OUT_DIR/yt-dlp$EXE_SUFFIX"

echo "==> 下载 ffmpeg"
TMP_FFMPEG="$OUT_DIR/ffmpeg.download"
curl -fL --retry 3 --progress-bar -o "$TMP_FFMPEG" "$FFMPEG_URL"
mv "$TMP_FFMPEG" "$OUT_DIR/ffmpeg$EXE_SUFFIX"
chmod +x "$OUT_DIR/ffmpeg$EXE_SUFFIX"

echo
echo "完成："
ls -lh "$OUT_DIR"
