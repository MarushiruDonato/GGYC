#!/usr/bin/env bash
# 只输出一个自带媒体运行库的 .pkg。传 --test 可对安装包内的应用做合成画面回环测试。
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ "$(uname -s)" != Darwin ]]; then echo '需要在 macOS 上运行' >&2; exit 1; fi
umask 022
bash scripts/fetch-gstreamer-mac.sh
source scripts/mac-env.sh
"$PKG_CONFIG" --modversion gstreamer-app-1.0
exec python3 scripts/bundle-mac.py "$@"
