#!/bin/sh
# reply9842 macOS installer — no Node.js required.
#
#   curl -fsSL https://raw.githubusercontent.com/jixoai/reply9842-rs/main/scripts/install.sh | sh
#
# Downloads the signed-update manifest, verifies the archive SHA-256, stops a
# running copy, installs to the fixed /Applications/reply9842.app path, removes
# stale versioned cache installs, and opens the installed app.
set -eu

APP_NAME="reply9842"
BUNDLE_NAME="${APP_NAME}.app"
APP_DIR="${REPLY9842_INSTALL_DIR:-/Applications}"
TARGET="${APP_DIR}/${BUNDLE_NAME}"
MANIFEST_URL="${REPLY9842_INSTALL_MANIFEST_URL:-https://github.com/jixoai/reply9842-rs/releases/download/latest/latest.json}"
MIRROR="${REPLY9842_INSTALL_MIRROR-https://gh-proxy.com}"

fail() {
  printf 'reply9842 安装失败：%s\n' "$1" >&2
  exit 1
}

log() {
  printf 'reply9842: %s\n' "$1"
}

case "$(uname -s)" in
  Darwin) ;;
  *) fail "sh 安装脚本仅支持 macOS；Windows 请使用 PowerShell 安装脚本。" ;;
esac

ARCH="$(uname -m)"
case "$ARCH" in
  arm64|aarch64) ;;
  *) fail "GUI 仅提供 macOS Apple Silicon (arm64) 版本，当前架构：$ARCH" ;;
esac

command -v curl >/dev/null 2>&1 || fail "缺少 curl。"
command -v tar >/dev/null 2>&1 || fail "缺少 tar。"
command -v plutil >/dev/null 2>&1 || fail "缺少 plutil（macOS 自带）。"

TMP="$(mktemp -d "${TMPDIR:-/tmp}/reply9842-install.XXXXXX")"
cleanup() {
  rm -rf "$TMP"
}
trap cleanup EXIT INT TERM

# Fetch a URL, trying the configured mirror prefix first when the URL is a
# GitHub URL. MIRROR=direct skips the mirror.
fetch_to() {
  url="$1"
  out="$2"
  candidates=""
  case "$MIRROR" in
    ""|direct|DIRECT) candidates="$url" ;;
    *)
      prefix="${MIRROR%/}"
      if printf '%s' "$url" | grep -q '^https://github\.com/'; then
        candidates="${prefix}/${url}
${url}"
      else
        candidates="$url"
      fi
      ;;
  esac
  old_ifs="$IFS"
  IFS='
'
  failed=1
  for candidate in $candidates; do
    IFS="$old_ifs"
    [ -n "$candidate" ] || { IFS='
'; continue; }
    if curl -fsSL --retry 3 --retry-delay 2 --connect-timeout 20 --max-time 300 "$candidate" -o "$out"; then
      IFS='
'
      failed=0
      break
    fi
  done
  IFS="$old_ifs"
  [ "$failed" -eq 0 ] || fail "下载失败：$url"
}

manifest="$TMP/latest.json"
fetch_to "$MANIFEST_URL" "$manifest"
[ -s "$manifest" ] || fail "更新清单为空：$MANIFEST_URL"

extract_manifest() {
  plutil -extract "$1" raw -o - - < "$manifest" 2>/dev/null | tr -d '\r'
}

version="$(extract_manifest version)"
archive_url="$(extract_manifest 'platforms.macos-aarch64.url')"
expected_sha="$(extract_manifest 'platforms.macos-aarch64.sha256')"
expected_size="$(extract_manifest 'platforms.macos-aarch64.size' || true)"
[ -n "$version" ] || fail "更新清单缺少 version。"
[ -n "$archive_url" ] || fail "更新清单缺少 macOS 产物地址。"
[ -n "$expected_sha" ] || fail "更新清单缺少 macOS 产物 SHA-256。"

archive="$TMP/${APP_NAME}-${version}.tar.gz"
log "下载 ${BUNDLE_NAME} ${version} …"
fetch_to "$archive_url" "$archive"
[ -s "$archive" ] || fail "下载的安装包为空。"

if [ -n "$expected_size" ] && [ "$expected_size" != "null" ] 2>/dev/null; then
  actual_size="$(wc -c < "$archive" | tr -d ' ')"
  [ "$actual_size" = "$expected_size" ] || fail "安装包大小不符：期望 ${expected_size}，实际 ${actual_size}"
fi

if command -v shasum >/dev/null 2>&1; then
  actual_sha="$(shasum -a 256 "$archive" | awk '{print $1}')"
elif command -v sha256sum >/dev/null 2>&1; then
  actual_sha="$(sha256sum "$archive" | awk '{print $1}')"
else
  fail "缺少 SHA-256 校验工具（shasum / sha256sum）。"
fi
expected_sha="$(printf '%s' "$expected_sha" | tr 'A-F' 'a-f')"
actual_sha="$(printf '%s' "$actual_sha" | tr 'A-F' 'a-f')"
[ "$actual_sha" = "$expected_sha" ] || fail "安装包 SHA-256 校验失败（期望 ${expected_sha}，实际 ${actual_sha}）。"

# Stop a running copy so Contents can be swapped safely. A tray-only app keeps
# running with no window, so a graceful quit must be confirmed by waiting.
if command -v pgrep >/dev/null 2>&1; then
  if pgrep -f 'Contents/MacOS/reply9842' >/dev/null 2>&1; then
    log "退出正在运行的 ${APP_NAME} …"
    if command -v osascript >/dev/null 2>&1; then
      osascript -e 'if application id "com.jixoai.reply9842" is running then tell application id "com.jixoai.reply9842" to quit' >/dev/null 2>&1 || true
    fi
    i=0
    while pgrep -f 'Contents/MacOS/reply9842' >/dev/null 2>&1 && [ "$i" -lt 50 ]; do
      sleep 0.2
      i=$((i + 1))
    done
    if pgrep -f 'Contents/MacOS/reply9842' >/dev/null 2>&1; then
      pkill -TERM -f 'Contents/MacOS/reply9842' >/dev/null 2>&1 || true
      sleep 1
    fi
    if pgrep -f 'Contents/MacOS/reply9842' >/dev/null 2>&1; then
      pkill -KILL -f 'Contents/MacOS/reply9842' >/dev/null 2>&1 || true
      sleep 0.5
    fi
    pgrep -f 'Contents/MacOS/reply9842' >/dev/null 2>&1 && fail "reply9842 仍在运行，无法安全升级；请先退出应用后重试。"
  fi
fi

mkdir -p "$APP_DIR" 2>/dev/null || fail "无法创建 ${APP_DIR}：请检查权限。"
stamp="$$-$(date +%s)"
stage="$APP_DIR/.${BUNDLE_NAME}.install-${stamp}"
old="$APP_DIR/.${BUNDLE_NAME}.old-${stamp}"
rm -rf "$stage" "$old"
mkdir -p "$stage" || fail "无法在 ${APP_DIR} 创建临时目录：请检查写权限（通常需要管理员账户）。"
extracted_archive="$TMP/extracted"
mkdir -p "$extracted_archive"
tar -xzf "$archive" -C "$extracted_archive" || fail "解压安装包失败。"
source_app="$extracted_archive/$BUNDLE_NAME"
[ -d "$source_app" ] || fail "安装包内缺少 ${BUNDLE_NAME}。"
[ -x "$source_app/Contents/MacOS/reply9842" ] || fail "安装包内缺少可执行文件 Contents/MacOS/reply9842。"
ditto "$source_app" "$stage/$BUNDLE_NAME" >/dev/null 2>&1 || cp -R "$source_app" "$stage/$BUNDLE_NAME"
chmod 755 "$stage/$BUNDLE_NAME/Contents/MacOS/reply9842"

if [ -d "$TARGET" ]; then
  # Keep the .app directory inode (Dock pins and Launch Services identity):
  # swap only Contents, as the NSH updater itself does.
  mv "$TARGET/Contents" "$old" 2>/dev/null || fail "无法替换 ${TARGET}：请检查权限。"
  if ! mv "$stage/$BUNDLE_NAME/Contents" "$TARGET/Contents" 2>/dev/null; then
    mv "$old" "$TARGET/Contents" 2>/dev/null || true
    rm -rf "$stage"
    fail "写入 ${TARGET} 失败：请检查权限。"
  fi
  rm -rf "$old"
elif [ -e "$TARGET" ]; then
  mv "$TARGET" "$old" 2>/dev/null || fail "无法移开旧文件 ${TARGET}。"
  if ! mv "$stage/$BUNDLE_NAME" "$TARGET" 2>/dev/null; then
    mv "$old" "$TARGET" 2>/dev/null || true
    rm -rf "$stage"
    fail "安装到 ${TARGET} 失败：请检查权限。"
  fi
  rm -rf "$old"
else
  mv "$stage/$BUNDLE_NAME" "$TARGET" 2>/dev/null || { rm -rf "$stage"; fail "安装到 ${TARGET} 失败：请检查权限。"; }
fi
rm -rf "$stage"

# Remove stale versioned cache installs created by the old npm launcher.
for cache_base in "${XDG_CACHE_HOME:-$HOME/.cache}/reply9842" "$HOME/.cache/reply9842"; do
  [ -d "$cache_base/rs" ] || continue
  for version_dir in "$cache_base/rs"/*; do
    [ -d "$version_dir/gui" ] || continue
    rm -rf "$version_dir/gui" 2>/dev/null || true
  done
done

log "已安装到 ${TARGET}"
open -n "$TARGET" || fail "已安装，但打开应用失败：请手动打开 ${TARGET}"
