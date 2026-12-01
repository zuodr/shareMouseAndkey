#!/bin/bash
# 生成 macOS 分发包。
#
#   在项目根目录执行：  bash packaging/macos/build-dmg.sh
#
# 产出（都放在 dist/ 下）：
#   SKM-<版本>-macos.dmg   磁盘映像，打开后把 SKM 拖进「应用程序」
#   SKM.app                 应用本体，也可以直接双击运行
#
# 只用系统自带的 hdiutil 与 codesign，不依赖 create-dmg 之类需要额外安装的工具。

set -euo pipefail

# 自动化调用时传 --quiet，跳过完成弹窗与打开 Finder。
# 传 --universal 生成 x86_64 + arm64 通用包：一台机器上打出来，两种 Mac 都能原生运行。
QUIET=0
UNIVERSAL=0
for arg in "$@"; do
    case "$arg" in
        --quiet) QUIET=1 ;;
        --universal) UNIVERSAL=1 ;;
    esac
done

cd "$(dirname "$0")/../.."
ROOT="$PWD"

if [[ "$(uname)" != "Darwin" ]]; then
    echo "错误：本脚本只能在 macOS 上运行。" >&2
    exit 1
fi

# ---- 版本号取自工作区根 Cargo.toml（各 crate 用 version.workspace = true）----
VERSION=$(grep -m1 '^version' Cargo.toml | sed 's/.*"\(.*\)".*/\1/')
VERSION=${VERSION:-0.1.0}

APP_NAME="SKM"
BUNDLE_ID="com.skm.sharedkeyboardmouse"

# 带上构建时刻：同一版本会反复构建，不加时间戳的话后一次会静默覆盖前一次，
# 出问题时想退回上一个包都找不到。
STAMP=$(date +%Y%m%d-%H%M%S)
ARCH_TAG=""
[[ $UNIVERSAL -eq 1 ]] && ARCH_TAG="-universal"
TAG="${VERSION}-macos-${STAMP}${ARCH_TAG}"
BUNDLE="$ROOT/dist/${APP_NAME}-${TAG}/${APP_NAME}.app"
DMG="$ROOT/dist/${APP_NAME}-${TAG}.dmg"

echo "==> 构建发布版 (v${VERSION})"
cargo build --release -p skm-app

BIN="$ROOT/target/release/skm-app"

if [[ $UNIVERSAL -eq 1 ]]; then
    # Apple Silicon 的机器上跑 x86_64 二进制要靠 Rosetta，输入类权限（输入监控）
    # 在翻译层下更容易出问题。通用包让两种 Mac 都原生运行，省掉这层不确定性。
    echo "==> 构建 arm64 并合并为通用二进制"
    rustup target add aarch64-apple-darwin >/dev/null 2>&1 \
        || { echo "错误：无法安装 aarch64-apple-darwin 目标。" >&2; exit 1; }
    cargo build --release -p skm-app --target aarch64-apple-darwin
    ARM_BIN="$ROOT/target/aarch64-apple-darwin/release/skm-app"
    [[ -f "$ARM_BIN" ]] || { echo "错误：找不到 $ARM_BIN" >&2; exit 1; }
    # 写到独立路径，避免覆盖 cargo 的原生产物、打乱它的增量构建记录。
    UNIVERSAL_BIN="$ROOT/target/release/skm-app-universal"
    lipo -create "$BIN" "$ARM_BIN" -output "$UNIVERSAL_BIN"
    BIN="$UNIVERSAL_BIN"
    echo "    架构：$(lipo -archs "$BIN")"
fi

[[ -f "$BIN" ]] || { echo "错误：找不到 $BIN" >&2; exit 1; }

# ---- 组装 .app ----
echo "==> 组装 ${APP_NAME}.app"
mkdir -p "$(dirname "$BUNDLE")"
rm -rf "$BUNDLE"
mkdir -p "$BUNDLE/Contents/MacOS" "$BUNDLE/Contents/Resources"

cp "$BIN" "$BUNDLE/Contents/MacOS/${APP_NAME}"
chmod +x "$BUNDLE/Contents/MacOS/${APP_NAME}"

# 图标：把 PNG 转成 .icns，用系统自带的 iconutil
if [[ -f "$ROOT/assets/icon.png" ]]; then
    ICONSET=$(mktemp -d)/icon.iconset
    mkdir -p "$ICONSET"
    for size in 16 32 64 128 256 512; do
        sips -z $size $size "$ROOT/assets/icon.png" \
            --out "$ICONSET/icon_${size}x${size}.png" >/dev/null 2>&1
        double=$((size * 2))
        sips -z $double $double "$ROOT/assets/icon.png" \
            --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null 2>&1
    done
    iconutil -c icns "$ICONSET" -o "$BUNDLE/Contents/Resources/${APP_NAME}.icns" 2>/dev/null \
        && ICON_ENTRY="<key>CFBundleIconFile</key><string>${APP_NAME}</string>" \
        || ICON_ENTRY=""
    rm -rf "$(dirname "$ICONSET")"
else
    ICON_ENTRY=""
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
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>LSMinimumSystemVersion</key>
    <string>10.13</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.utilities</string>
    <key>NSLocalNetworkUsageDescription</key>
    <string>SKM 需要通过局域网与另一台电脑共享键盘和鼠标。请点允许，否则对端能连上端口但无法完成加密。</string>
    ${ICON_ENTRY}
</dict>
</plist>
PLIST

# ---- ad-hoc 签名 ----
#
# macOS 的权限系统（TCC）用代码签名来认应用。裸二进制没有稳定标识，每次重新
# 编译都被当成新程序，之前授予的「辅助功能」「输入监控」随之失效。ad-hoc 签名
# 不需要开发者证书，但必须显式写入指定要求（designated requirement）。
#
# 只写 --sign - 时，指定要求会落成二进制的 cdhash，重编译即变；旧版打出 8/25
# 那个 dmg 就是这么签的，结果对方重装一次就要重新授权。这里与 make-macos-app.sh
# 保持一致，把指定要求固定为 bundle id。
echo "==> ad-hoc 签名（稳定指定要求）"
REQ="=designated => identifier \"$BUNDLE_ID\""
codesign --force --deep --sign - --identifier "$BUNDLE_ID" -r "$REQ" "$BUNDLE" 2>/dev/null \
    || echo "警告：签名失败，重新编译后可能需要重新授权。" >&2
if codesign --verify --deep --strict "$BUNDLE" 2>/dev/null; then
    echo "    指定要求：$(codesign -d -r- "$BUNDLE" 2>&1 | sed -n 's/.*designated => //p')"
else
    echo "警告：签名校验未通过。" >&2
fi

xattr -cr "$BUNDLE" 2>/dev/null || true

# ---- 打成 dmg ----
#
# 映像里放一个指向 /Applications 的替身，用户拖过去即完成安装 —— 这是 macOS
# 上最常见的安装方式。程序首次运行时若发现自己不在「应用程序」里，还会再问
# 一次是否搬过去，两条路互为兜底。
echo "==> 制作磁盘映像"
STAGE=$(mktemp -d)
cp -R "$BUNDLE" "$STAGE/"
ln -s /Applications "$STAGE/应用程序"

for doc in README.md GUIDE.md; do
    [[ -f "$ROOT/$doc" ]] && cp "$ROOT/$doc" "$STAGE/"
done

rm -f "$DMG"
hdiutil create \
    -volname "${APP_NAME} ${VERSION}" \
    -srcfolder "$STAGE" \
    -ov -format UDZO \
    "$DMG" >/dev/null

rm -rf "$STAGE"

SIZE=$(du -h "$DMG" | cut -f1)
DMG_NAME=$(basename "$DMG")

echo
echo "========================================"
echo "  打包完成"
echo "========================================"
echo
echo "  安装包： $DMG"
echo "  大小：   $SIZE"
echo "  版本：   v${VERSION}"
echo
echo "分发这个 dmg 即可。同名目录是打包前的 .app，可直接双击验证这次构建。"
echo "对方打开 dmg 后把 SKM 拖到「应用程序」，"
echo "首次启动需在「系统设置 → 隐私与安全性」里为 SKM 开启：辅助功能、输入监控。"
echo

if [[ "$QUIET" -eq 0 ]]; then
    # 从 Finder 双击运行时终端窗口可能一闪而过，上面这些一个字都看不到，
    # 所以再给一个不依赖终端的提示，并直接把产物所在位置打开。
    open -R "$DMG" 2>/dev/null || true
    osascript -e "display dialog \"打包完成

${DMG_NAME}
${SIZE}

已在访达中选中该文件。\" buttons {\"好\"} default button 1 with title \"SKM 打包完成\" with icon note" >/dev/null 2>&1 || true
fi
