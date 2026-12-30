# GGYC AMF encoder changes

The source archive in this directory contains the GStreamer 1.28.7 AMF
plugin. See `COPYING` and the licenses in the source headers. The CMake
build uses the already patched files in `src/`. Run `.\native\build.ps1`
from the repository root to build the two Windows plugins.

## Reconstructing the sources

Extract `amfcodec-1.28.7-source.tar.xz` into an empty directory. From its
root, apply the following patches in order with `git apply -p1`. Each path
in the patches is relative to the extracted tree under `sys/amfcodec/`.

1. `first-output.patch` waits up to 7 ms for the current frame in the
   ultra-low-latency and low-latency usages, instead of delivering it with the next one.
2. `dynamic-bitrate.patch` applies live bitrate changes without reopening the
   H.264 or HEVC encoder and forcing a new keyframe.
3. `h264-level.patch` selects an H.264 level from the frame dimensions,
   rate and bitrate before AMF initialization. It publishes the adapter's
   macroblock limit as `ggyc-h264-max-macroblocks-per-second`. GGYC uses
   this limit to negotiate a supported frame rate and report it to the client.

The four modified files are `gstamfencoder.cpp`, `gstamfencoder.h`,
`gstamfh264enc.cpp` and `gstamfh265enc.cpp`. Check the patched files against
`src/` with line endings normalized.

## Compatibility checks

For a level 5.2 adapter, test H.264 at 720p144, 1080p144, 1440p90 and
2160p60. A 2160p144 request should use the highest supported preset, 60 fps.
Level 6.1 adapters can retain 2160p144. Check the encoded SPS and the
reported profile. The GStreamer 1.28 H.264 parser uses the 4.1 luma rate
limit for 4.2 and may discard 720p144 timing. The plugin prefers 5.0 for
this case when the hardware supports it.
