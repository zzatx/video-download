#!/usr/bin/env bash
# 把 release 构建产物 + 内置的 yt-dlp / ffmpeg 打成可分发的包。
#
# 用法：scripts/package.sh <target> <名称>
#   例：scripts/package.sh aarch64-apple-darwin macos-arm64
#
# 产物（均在 dist/ 下）：
#   macOS   video-download-<名称>.app + 同名 .zip
#   Windows video-download-<名称>.zip（内含 exe 与 bin/）
#   Linux   video-download-<名称>.tar.gz（内含可执行文件与 bin/）

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

TARGET="${1:?用法：scripts/package.sh <target> <名称>}"
NAME="${2:?用法：scripts/package.sh <target> <名称>}"

BIN_DIR="resources/bin"
DIST="dist"
mkdir -p "$DIST"

case "$TARGET" in
  *windows*) EXE=".exe" ;;
  *)         EXE="" ;;
esac

APP_BIN="target/$TARGET/release/video-download$EXE"
if [[ ! -f "$APP_BIN" ]]; then
  echo "找不到构建产物：${APP_BIN}（先执行 cargo build --release --target ${TARGET} -p vd-app）" >&2
  exit 1
fi

for dep in "yt-dlp$EXE" "ffmpeg$EXE"; do
  if [[ ! -f "$BIN_DIR/$dep" ]]; then
    echo "缺少内置程序 ${BIN_DIR}/${dep}，请先运行 scripts/fetch-binaries.sh --target ${TARGET}" >&2
    exit 1
  fi
done

case "$TARGET" in
  *apple-darwin)
    # 按架构区分，避免 arm64 / x64 的 .app 互相覆盖。
    APP="$DIST/video-download-$NAME.app"
    rm -rf "$APP"
    mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/bin"
    cp "$APP_BIN" "$APP/Contents/MacOS/video-download"
    cp "$BIN_DIR/yt-dlp$EXE" "$BIN_DIR/ffmpeg$EXE" "$APP/Contents/Resources/bin/"

    cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>视频下载器</string>
  <key>CFBundleDisplayName</key>
  <string>视频下载器</string>
  <key>CFBundleIdentifier</key>
  <string>dev.local.video-download</string>
  <key>CFBundleExecutable</key>
  <string>video-download</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1.0</string>
  <key>CFBundleVersion</key>
  <string>0.1.0</string>
  <key>LSMinimumSystemVersion</key>
  <string>11.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSAppTransportSecurity</key>
  <dict>
    <key>NSAllowsArbitraryLoads</key>
    <true/>
  </dict>
</dict>
</plist>
PLIST

    # ad-hoc 签名：未签名的 .app 在部分 macOS 版本上无法启动。
    if command -v codesign >/dev/null 2>&1; then
      codesign --force --sign - "$APP" >/dev/null 2>&1 || echo "提示：ad-hoc 签名失败，已跳过"
    fi

    rm -f "$DIST/video-download-$NAME.zip"
    ditto -c -k --keepParent "$APP" "$DIST/video-download-$NAME.zip"
    echo "产物：$DIST/video-download-$NAME.zip"
    ;;

  *windows*)
    OUT="$DIST/video-download-$NAME"
    rm -rf "$OUT"
    mkdir -p "$OUT/bin"
    cp "$APP_BIN" "$OUT/"
    cp "$BIN_DIR/yt-dlp$EXE" "$BIN_DIR/ffmpeg$EXE" "$OUT/bin/"

    rm -f "$DIST/video-download-$NAME.zip"
    (cd "$DIST" && 7z a -tzip "video-download-$NAME.zip" "video-download-$NAME" >/dev/null)
    echo "产物：$DIST/video-download-$NAME.zip"
    ;;

  *)
    OUT="$DIST/video-download-$NAME"
    rm -rf "$OUT"
    mkdir -p "$OUT/bin"
    cp "$APP_BIN" "$OUT/"
    cp "$BIN_DIR/yt-dlp$EXE" "$BIN_DIR/ffmpeg$EXE" "$OUT/bin/"
    chmod +x "$OUT/video-download" "$OUT/bin/"*

    rm -f "$DIST/video-download-$NAME.tar.gz"
    tar -czf "$DIST/video-download-$NAME.tar.gz" -C "$DIST" "video-download-$NAME"
    echo "产物：$DIST/video-download-$NAME.tar.gz"
    ;;
esac
