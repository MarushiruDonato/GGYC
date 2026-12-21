#!/usr/bin/env bash
# 在 macOS 上为 cargo 准备 GStreamer 的 pkg-config 环境。
# 用法：source scripts/mac-env.sh   （之后可以直接运行 cargo build / cargo test）
#
# .cargo/config.toml 的 [env] 写的是 Windows 路径；Cargo 不会覆盖已存在的环境变量，
# 所以这里必须把 PKG_CONFIG / PKG_CONFIG_LIBDIR / PKG_CONFIG_PATH 全部导出。

GGYC_REPO="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")/.." && pwd)"
GST_FW="/Library/Frameworks/GStreamer.framework/Versions/1.0"
if [ -d "$GGYC_REPO/target/mac-gstreamer/lib/pkgconfig" ]; then
    GST_FW="$GGYC_REPO/target/mac-gstreamer"
fi
if ! command -v cargo >/dev/null 2>&1 && [ -f "$HOME/.cargo/env" ]; then
    source "$HOME/.cargo/env"
fi
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-13.0}"
if [ -d "$GST_FW/lib/pkgconfig" ]; then
    GGYC_PC_DIR="$GST_FW/lib/pkgconfig"
    GGYC_GST_LIB="$GST_FW/lib"
    export GST_PLUGIN_SYSTEM_PATH_1_0="$GGYC_GST_LIB/gstreamer-1.0"
    if [ "$GST_FW" = "$GGYC_REPO/target/mac-gstreamer" ]; then
        # 避免扫描开发包中的无关插件（含 Python）。与独立应用使用相同的清单。
        GGYC_DEV_PLUGINS="$GGYC_REPO/target/mac-work/client-plugins"
        mkdir -p "$GGYC_DEV_PLUGINS"
        while IFS= read -r plugin; do
            ln -sf "$GGYC_GST_LIB/gstreamer-1.0/libgst$plugin.dylib" "$GGYC_DEV_PLUGINS/"
        done < "$GGYC_REPO/scripts/mac-plugins.txt"
        export GST_PLUGIN_SYSTEM_PATH_1_0="$GGYC_DEV_PLUGINS"
        export GST_REGISTRY_1_0="$GGYC_REPO/target/mac-work/dev-registry.bin"
    fi
    export GST_REGISTRY_FORK=no
    if [ -x "$GST_FW/bin/pkg-config" ]; then
        GGYC_PKG_CONFIG="$GST_FW/bin/pkg-config"
    else
        GGYC_PKG_CONFIG="$(command -v pkg-config || true)"
    fi
elif command -v brew >/dev/null 2>&1; then
    HB_PREFIX="$(brew --prefix)"
    GGYC_GST_LIB="$HB_PREFIX/lib"
    GGYC_PKG_CONFIG="$(command -v pkg-config || true)"
    # libffi 等 keg-only 依赖的 .pc 不在 $HB_PREFIX/lib/pkgconfig；
    # 用 Homebrew pkgconf 自己的默认搜索路径（含 os/mac/pkgconfig 下的系统 libffi）。
    if [ -n "$GGYC_PKG_CONFIG" ]; then
        GGYC_PC_DIR="$("$GGYC_PKG_CONFIG" --variable pc_path pkg-config 2>/dev/null)"
    fi
    GGYC_PC_DIR="${GGYC_PC_DIR:-$HB_PREFIX/lib/pkgconfig}"
else
    echo "找不到 GStreamer：请安装 GStreamer.framework 或 Homebrew 版 gstreamer" >&2
    return 1 2>/dev/null || exit 1
fi

if [ -z "$GGYC_PKG_CONFIG" ]; then
    echo "找不到 pkg-config：请先安装（例如 brew install pkg-config）" >&2
    return 1 2>/dev/null || exit 1
fi

export PKG_CONFIG="$GGYC_PKG_CONFIG"
export PKG_CONFIG_LIBDIR="$GGYC_PC_DIR"
export PKG_CONFIG_PATH="$GGYC_PC_DIR"
export GSTREAMER_1_0_ROOT_MSVC_X86_64=""
# framework 的 dylib 用 @rpath 安装名，运行时需要 rpath（见 app/build.rs）
export GGYC_GST_LIB_DIR="$GGYC_GST_LIB"
export DYLD_FALLBACK_LIBRARY_PATH="$GGYC_GST_LIB${DYLD_FALLBACK_LIBRARY_PATH:+:$DYLD_FALLBACK_LIBRARY_PATH}"
