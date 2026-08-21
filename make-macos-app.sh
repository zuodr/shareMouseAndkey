#!/bin/bash
# 把编译好的二进制打包成可双击运行的 SKM.app
#
# 用法：在 Mac 上的项目根目录执行
#     bash make-macos-app.sh
#
# 为什么必须打包成 .app：
#   macOS 的权限系统（TCC）用代码签名来标识一个应用。裸二进制没有稳定标识，
#   每次 cargo build 之后系统都会当成一个全新的程序，之前授予的「辅助功能」
#   和「输入监控」权限随之失效。打成 .app 并做 ad-hoc 签名后，标识由 bundle
#   id 决定，重新编译也不会掉权限。

set -euo pipefail

APP_NAME="SKM"
BUNDLE="${APP_NAME}.app"
BIN_SRC="target/release/skm-app"
BUNDLE_ID="com.skm.sharedkeyboardmouse"
VERSION="0.1.0"

# ---- 前置检查 ----

if [[ "$(uname)" != "Darwin" ]]; then
    echo "错误：本脚本只能在 macOS 上运行。" >&2
    exit 1
fi

if ! command -v cargo >/dev/null 2>&1; then
    echo "错误：还没有安装 Rust。" >&2
    echo "打开 https://rustup.rs 按提示安装，装好后重新打开终端再运行本脚本。" >&2
    exit 1
fi

echo "==> 编译 release"
cargo build --release

if [[ ! -f "$BIN_SRC" ]]; then
    echo "错误：编译后仍找不到 $BIN_SRC" >&2
    exit 1
fi

# ---- 构建 bundle 结构 ----

echo "==> 创建 $BUNDLE"
rm -rf "$BUNDLE"
mkdir -p "$BUNDLE/Contents/MacOS"
mkdir -p "$BUNDLE/Contents/Resources"

cp "$BIN_SRC" "$BUNDLE/Contents/MacOS/${APP_NAME}"
chmod +x "$BUNDLE/Contents/MacOS/${APP_NAME}"

ICON_SRC="assets/icon.png"
if [[ -f "$ICON_SRC" ]]; then
    echo "==> 写入应用图标"
    ICONSET="$(mktemp -d)/AppIcon.iconset"
    mkdir -p "$ICONSET"
    sips -z 16 16 "$ICON_SRC" --out "$ICONSET/icon_16x16.png" >/dev/null
    sips -z 32 32 "$ICON_SRC" --out "$ICONSET/icon_16x16@2x.png" >/dev/null
    sips -z 32 32 "$ICON_SRC" --out "$ICONSET/icon_32x32.png" >/dev/null
    sips -z 64 64 "$ICON_SRC" --out "$ICONSET/icon_32x32@2x.png" >/dev/null
    sips -z 128 128 "$ICON_SRC" --out "$ICONSET/icon_128x128.png" >/dev/null
    sips -z 256 256 "$ICON_SRC" --out "$ICONSET/icon_128x128@2x.png" >/dev/null
    sips -z 256 256 "$ICON_SRC" --out "$ICONSET/icon_256x256.png" >/dev/null
    sips -z 512 512 "$ICON_SRC" --out "$ICONSET/icon_256x256@2x.png" >/dev/null
    sips -z 512 512 "$ICON_SRC" --out "$ICONSET/icon_512x512.png" >/dev/null
    sips -z 1024 1024 "$ICON_SRC" --out "$ICONSET/icon_512x512@2x.png" >/dev/null
    iconutil -c icns "$ICONSET" -o "$BUNDLE/Contents/Resources/AppIcon.icns"
    rm -rf "$(dirname "$ICONSET")"
else
    echo "警告：找不到 $ICON_SRC，应用在 Finder 里会显示空白图标。" >&2
fi

cat > "$BUNDLE/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>${APP_NAME}</string>
    <key>CFBundleIdentifier</key>
    <string>${BUNDLE_ID}</string>
    <key>CFBundleName</key>
    <string>${APP_NAME}</string>
    <key>CFBundleDisplayName</key>
    <string>SKM 共享键鼠</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>LSMinimumSystemVersion</key>
    <string>10.13</string>
    <!-- 没有这一项，窗口在 Retina 屏上会被放大成模糊的位图 -->
    <key>NSHighResolutionCapable</key>
    <true/>
    <!-- 需要普通窗口和 Dock 图标，因此不设 LSUIElement -->
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
</dict>
</plist>
PLIST

# ---- ad-hoc 签名 ----
#
# 用 "-" 表示 ad-hoc 签名：不需要开发者证书，但会写入稳定的代码标识，
# 权限授予因此可以跨重新编译保留。
echo "==> ad-hoc 签名"
codesign --force --deep --sign - "$BUNDLE" 2>/dev/null || {
    echo "警告：签名失败，应用仍可运行，但每次重新编译后可能需要重新授权。" >&2
}

# ---- 清除隔离属性 ----
#
# 经由网络、AirDrop 或聊天软件传输的文件会被打上 quarantine 标记，
# 双击时会弹出「无法验证开发者」。本地构建的产物通常没有，清一次无妨。
xattr -cr "$BUNDLE" 2>/dev/null || true

echo
echo "完成：$(pwd)/$BUNDLE"
echo
echo "接下来："
echo "  1. 双击 $BUNDLE 启动"
echo "  2. 首次运行需要授权，在「系统设置 → 隐私与安全性」中："
echo "       · 辅助功能   → 添加 ${APP_NAME}"
echo "       · 输入监控   → 添加 ${APP_NAME}"
echo "     （拖动 $BUNDLE 到列表里，或点 + 号选择它）"
echo "  3. 授权后完全退出 ${APP_NAME} 再重新打开"
echo
echo "提示：授权对象现在是 ${APP_NAME} 本身，不再是终端。"
echo "     若之前授权过「终端」，可以从列表中移除。"
echo
echo "想放进「应用程序」文件夹："
echo "  rm -rf /Applications/${BUNDLE}"
echo "  mv ${BUNDLE} /Applications/"
echo "若图标仍是空白：在终端执行  killall Finder && killall Dock"
