#!/bin/bash
# 启动联调用的被控端（android/native/examples/test_host.rs）。第一次运行会用 ffmpeg 的软件编码器生成素材。
# 参数原样传给被控端：[端口] [--pair]
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
media="${GGYC_TEST_MEDIA:-$HOME/Library/Caches/ggyc-ios-test}"
mkdir -p "$media"
src='testsrc2=size=1920x1080:rate=60:duration=6'
run() { nice ffmpeg -y -loglevel error "$@"; }
[ -s "$media/v.h264" ] || run -f lavfi -i "$src" -pix_fmt yuv420p -c:v libx264 -preset veryfast -tune zerolatency \
  -b:v 8M -g 60 -bf 0 -x264-params aud=1:repeat-headers=1:scenecut=0 -f h264 "$media/v.h264"
[ -s "$media/v.hevc" ] || run -f lavfi -i "$src" -pix_fmt yuv420p -c:v libx265 -preset ultrafast -tune zerolatency \
  -b:v 6M -g 60 -x265-params log-level=error:aud=1:repeat-headers=1:scenecut=0:bframes=0:open-gop=0 -f hevc "$media/v.hevc"
[ -s "$media/a.opus" ] || run -f lavfi -i 'sine=frequency=440:duration=6:sample_rate=48000' -ac 2 -c:a libopus \
  -b:a 96k -frame_duration 10 -application lowdelay "$media/a.opus"
cd "$root"
cargo build --quiet --locked -p ggyc-android --example test_host
# 传文件时只读写这个临时的主目录，不碰真实文件
mkdir -p "$media/home/Desktop" "$media/home/Documents" "$media/home/Downloads"
export HOME="$media/home"
exec target/debug/examples/test_host "$media" "$@"
