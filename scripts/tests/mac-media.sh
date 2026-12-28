#!/usr/bin/env bash
# 本地合成测试。不访问屏幕、扬声器、麦克风或输入设备。
set -euo pipefail
cd "$(dirname "$0")/../.."
source scripts/mac-env.sh
libs="${1:-$GGYC_GST_LIB_DIR}"
work="$(mktemp -d "${TMPDIR:-/tmp}/ggyc-mac-media.XXXXXXXX")"
trap 'rm -rf "$work"' EXIT
for name in mac_audio mac_capture; do
    clang -O2 -fobjc-arc -Wall -Werror -Wno-deprecated-declarations -I native/mac-host \
        -I"$GGYC_GST_LIB_DIR/../include/opus" -Wl,-rpath,"$libs" "$libs/libopus.0.dylib" \
        -framework Foundation -framework CoreMedia -framework CoreGraphics -framework QuartzCore \
        -framework CoreVideo -framework VideoToolbox -framework ScreenCaptureKit -framework IOKit \
        "scripts/tests/$name.m" native/mac-host/GGMacAudio.m -o "$work/$name"
    if [[ "$name" == mac_audio ]]; then
        "$work/$name" "$work/test.opus-packets"
        GGYC_SYNTHETIC_OPUS="$work/test.opus-packets" cargo test --release --locked -p media-mac \
            --lib synthetic_opus_transport -- --ignored --nocapture
    else
        "$work/$name" "$work/long.hevc" | tee "$work/video.log"
        # 仅检查包数无法发现 HEVC 的参考帧断裂。还要确认每帧都能解码。
        ffmpeg -nostdin -hide_banner -v error -xerror -progress "$work/decode.log" \
            -hwaccel videotoolbox -f hevc -i "$work/long.hevc" -an -fps_mode passthrough \
            -f null - 2>"$work/decode.err" || { cat "$work/decode.err" >&2; exit 1; }
        [[ ! -s "$work/decode.err" ]] || { cat "$work/decode.err" >&2; exit 1; }
        encoded="$(sed -nE 's/^HEVC long stream encoded=([0-9]+) .*/\1/p' "$work/video.log")"
        decoded="$(sed -n 's/^frame=//p' "$work/decode.log" | tail -1)"
        echo "HEVC long stream decoded=$decoded expected=$encoded"
        [[ "$encoded" -gt 2048 && "$encoded" == "$decoded" ]]
    fi
done
