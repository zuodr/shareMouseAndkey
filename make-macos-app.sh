#!/bin/bash
# 把编译好的二进制打包成可双击运行的 SKM.app
#
# 用法：在 Mac 上的项目根目录执行
#     bash make-macos-app.sh
#
# 为什么必须打包成 .app，以及为什么不能用默认的 ad-hoc 签名：
#   macOS 的权限系统（TCC）按「指定要求」(designated requirement) 识别应用。
#   默认 ad-hoc 签名的指定要求是二进制的 cdhash，每次 cargo build 都会变，
#   系统把新包当成另一个程序，辅助功能开关看起来是开的，AXIsProcessTrusted
#   却仍返回 false，于是每次打开都再要一次授权。
#   这里把指定要求固定为 bundle id，同一应用的重新编译仍能沿用已授权限。

set -euo pipefail

# Cursor 等环境会改写 CARGO_TARGET_DIR，打包脚本必须用项目内的 target。
unset CARGO_TARGET_DIR || true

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
    <key>NSLocalNetworkUsageDescription</key>
    <string>SKM 需要通过局域网与另一台电脑共享键盘和鼠标。请点允许，否则对端能连上端口但无法完成加密。</string>
</dict>
</plist>
PLIST

# ---- 签名 ----
#
# 仍用 ad-hoc（不需要 Apple 开发者证书），但显式写入只含 bundle id 的指定要求。
# 不加这一行时，指定要求是 cdhash，重编即失效。
echo "==> 签名（稳定指定要求）"
REQ="=designated => identifier \"$BUNDLE_ID\""
if ! codesign --force --deep --sign - --identifier "$BUNDLE_ID" -r "$REQ" "$BUNDLE"; then
    echo "错误：签名失败。" >&2
    exit 1
fi
echo "    指定要求：$(codesign -d -r- "$BUNDLE" 2>&1 | sed -n 's/.*designated => //p')"
if ! codesign --verify --deep --strict "$BUNDLE"; then
    echo "错误：签名校验失败。" >&2
    exit 1
fi

# ---- 清除隔离属性 ----
#
# 经由网络、AirDrop 或聊天软件传输的文件会被打上 quarantine 标记，
# 双击时会弹出「无法验证开发者」。本地构建的产物通常没有，清一次无妨。
xattr -cr "$BUNDLE" 2>/dev/null || true

install_to_applications() {
    local dest="/Applications/${BUNDLE}"
    echo "==> 安装到 $dest"
    if pgrep -x "$APP_NAME" >/dev/null 2>&1; then
        echo "    正在退出已运行的 ${APP_NAME}…"
        pkill -x "$APP_NAME" 2>/dev/null || true
        sleep 0.6
    fi
    rm -rf "$dest"
    cp -R "$BUNDLE" "$dest"
    xattr -cr "$dest" 2>/dev/null || true
    echo "    已更新 $dest"
}

if [[ -d "/Applications/${BUNDLE}" ]]; then
    install_to_applications
else
    echo
    echo "尚未安装到「应用程序」。需要的话执行："
    echo "  rm -rf /Applications/${BUNDLE} && cp -R $(pwd)/${BUNDLE} /Applications/"
fi

echo
echo "完成：$(pwd)/$BUNDLE"
echo
echo "接下来："
echo "  1. 若「辅助功能」列表里已有旧的 SKM，先删掉再把新的 SKM.app 拖进去"
echo "  2. 打开 ${APP_NAME}，点「打开系统设置授权」，打开 SKM 的开关"
echo "  3. 回到窗口点「我已打开开关，重启」——不要只点 Dock 图标，那不会换新进程"
echo
echo "提示：授权对象是 ${APP_NAME} 本身，不是终端。"
