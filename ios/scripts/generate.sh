#!/bin/bash
# 生成 GGYC.xcodeproj。版本号取自仓库工作区的 Cargo.toml。
set -euo pipefail
cd "$(dirname "$0")/.."
GGYC_VERSION=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)".*/\1/p' ../Cargo.toml | tr -d '\r')
export GGYC_VERSION
xcodegen generate --quiet
