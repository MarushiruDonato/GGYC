#!/usr/bin/env bash
# 生成自带媒体运行库的本机架构 .app 和 ZIP，不改系统的 GStreamer 安装。
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ "$(uname -s)" != Darwin ]]; then echo '需要在 macOS 上运行' >&2; exit 1; fi
bash scripts/fetch-gstreamer-mac.sh
source scripts/mac-env.sh
"$PKG_CONFIG" --modversion gstreamer-app-1.0
cargo build --locked --release -p app --bin ggyc
python3 scripts/bundle-mac.py
