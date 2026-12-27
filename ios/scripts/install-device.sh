#!/bin/bash
# 编译、签名并安装到已连接的 iPhone 或 iPad。要在 Mac 桌面的终端里运行，SSH 会话用不了钥匙串里的签名私钥。
# 用法：install-device.sh [设备 UDID]，不填就用第一台已连接的真机。
set -euo pipefail
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
cd "$(dirname "$0")/.."

device=${1:-$(xcrun devicectl list devices 2>/dev/null | grep physical | grep -w connected | grep -oE '[0-9A-F]{8}-[0-9A-F]{16}' | head -1 || true)}
if [ -z "$device" ]; then
    echo "没有找到已连接的 iPhone 或 iPad，请插好数据线并解锁设备" >&2
    exit 1
fi

mkdir -p build
[ -d GGYC.xcodeproj ] || scripts/generate.sh
echo "正在编译并签名，完整日志在 $PWD/build/device-log.txt"
if ! xcodebuild -project GGYC.xcodeproj -scheme GGYC -configuration Release -destination "id=$device" \
    -derivedDataPath build/device -allowProvisioningUpdates build > build/device-log.txt 2>&1; then
    grep -E 'error:|errSec' build/device-log.txt | sort -u >&2 || true
    echo "编译或签名失败" >&2
    exit 1
fi

app=build/device/Build/Products/Release-iphoneos/GGYC.app
xcrun devicectl device install app --device "$device" "$app"
echo "安装完成"
