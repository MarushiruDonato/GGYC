# lanscreencapsrc

Derived from gst-plugins-bad 1.28.7 `sys/d3d11` (`gstd3d11screencapturesrc`, `gstd3d11screencapture`,
`gstd3d11dxgicapture`, `gstd3d11winrtcapture`), LGPL-2.1-or-later (see `COPYING`).
`src/include/gst/d3d11/*-private.h` and `src/include/gst/d3dshader/*.h` are verbatim upstream headers
(exported private symbols of the 1.28.7 runtime DLLs). `upstream.diff` shows all changes to the four
derived files (renames included).

Changes: types renamed `GstLan*` / element `lanscreencapsrc` (no clash with the stock plugin); new
`capture-mode` (tick|event), `idle-repeat`, `rate-tolerance`, `stats`, `age-log`; backends get
`wait_frame` and a freshness/content-time output; DXGI acquire no longer holds the device lock while
blocking; WGC event mode uses FrameArrived with a 3-buffer pool; MinGW shims (no interop header,
hand-written FrameArrived handler, `lanutils.*` replaces `gstd3d11pluginutils`). The device provider
is not ported. `tick` mode keeps the stock code path.

Build: `.venv\Scripts\python.exe native\screencap\build.py` (MSYS2 mingw64 on PATH).
