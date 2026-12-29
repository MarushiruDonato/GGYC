# lanscreencapsrc

The four D3D11 capture translation units and their headers come from
[GStreamer 1.28.7, sys/d3d11](https://gitlab.freedesktop.org/gstreamer/gstreamer/-/tree/1.28.7/subprojects/gst-plugins-bad/sys/d3d11).
They are licensed under LGPL-2.1-or-later (see `COPYING`). The private headers
under `src/include/gst/d3d11` and `src/include/gst/d3dshader` are used with the
matching GStreamer runtime.

## Build on Windows

Run `.\native\build.ps1` from the repository root with Visual Studio 2022,
CMake and the GStreamer MSVC x86_64 development kit. Pass `-GstRoot` to
select a different SDK. The default Release build writes the plugins to
`native/build/plugins`.

## Local changes

* The `GstLan*` types and `lanscreencapsrc` element coexist with the stock
  plugin. The local `lanutils.*` helpers replace the plugin utility layer.
  The device provider is omitted.
* The source supports tick and event capture, idle repeats, minimum frame
  spacing and rate tolerance. Capture backends expose frame readiness. The
  source retains its clock while sampling timestamps and bounds running
  time at zero.
* DXGI releases the device lock before waiting. Idle polling backs off
  until a fresh frame arrives. Each streaming thread waits on its own timer.
* WGC uses a three-buffer event pool. Resizing marks the old generation
  stale, drains callbacks and recreates the pool outside the capture lock.
  A post-resize read handles a static desktop. The timer period is released
  only when its request succeeded.

## Reproducing the patch

For both `.cpp` and `.h`, place the upstream files in `upstream/` under the
local basenames in the following order. `upstream.diff` compares these
eight files with `src/`. It excludes GGYC-specific plugin glue and build files.

| GStreamer basename | Local basename |
| --- | --- |
| gstd3d11screencapture | lancapture |
| gstd3d11screencapturesrc | lancapturesrc |
| gstd3d11dxgicapture | landxgicapture |
| gstd3d11winrtcapture | lanwinrtcapture |

For each file, append the output of
`diff -u --suppress-blank-empty --label upstream/FILE --label src/FILE upstream/FILE src/FILE`
to a fresh patch. Check that applying the patch to the renamed 1.28.7
sources reproduces the eight checked-in files.
