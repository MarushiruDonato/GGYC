#!/bin/bash
# 把移动端主控核心编成静态库，由 Xcode 的构建阶段调用。
set -euo pipefail
platform=${PLATFORM_NAME:-iphonesimulator}
case "$platform" in
  iphoneos) target=aarch64-apple-ios ;;
  iphonesimulator) target=aarch64-apple-ios-sim ;;
  *) echo "error: 不支持的平台 $platform" >&2; exit 1 ;;
esac
root=$(cd "$(dirname "$0")/../.." && pwd)
out="$root/ios/build/rust/$platform"
cd "$root"
# Xcode 设的 SDKROOT 等变量会让构建脚本和过程宏也按 iOS 编译，这里只留需要的
env -i HOME="$HOME" PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin" \
  IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-26.1}" \
  cargo rustc --locked --release -p ggyc-android --lib --crate-type staticlib --target "$target"
mkdir -p "$out"
cmp -s "target/$target/release/libggyc_android.a" "$out/libggyc_android.a" ||
  cp "target/$target/release/libggyc_android.a" "$out/libggyc_android.a"
