<p align="center">
  <img src="assets/logo/logo-square.png" width="120" alt="GG Remote">
</p>

<h1 align="center">GG Remote (GGYC)</h1>

<p align="center"><strong>A low-latency, peer-to-peer remote desktop and file transfer tool. No account required.</strong></p>

<p align="center">
  Currently released for Windows and Android; the Mac and iOS versions exist in source and can be built by hand.<br>
  Direct connection on LAN, NAT hole punching over the internet; video, audio, input, clipboard and files never go through a media relay.
</p>

<p align="center"><a href="README.md">简体中文</a> · English</p>

<p align="center">
  <a href="https://github.com/MarushiruDonato/GGYC/releases">Download</a> ·
  <a href="docs/usage.en.md">Usage</a> ·
  <a href="docs/macos.en.md">macOS notes</a> ·
  <a href="docs/troubleshooting.en.md">Troubleshooting</a> ·
  <a href="docs/building.en.md">Build from source</a>
</p>

<p align="center">
  <img src="assets/screenshots/overview.webp" width="100%" alt="GG Remote main window on Windows and device page on Android">
</p>

## Features

- **P2P connection**: video traffic and keyboard/mouse input never pass through a third-party relay; they travel directly between the two devices.
- **No account, the device is the identity**: an 8-digit pairing code establishes trust, then devices connect directly; temporary help uses a one-off code and saves nothing.
- **Fast, and steady**: hardware encode/decode end to end, up to 4K 144 fps, with dedicated recovery and bitrate control for packet loss, jitter and changing bandwidth.
- **More than a remote screen**: keyboard and mouse, multiple monitors, system audio, clipboard, and resumable two-way file transfer.
- **Android controller**: touch gestures, direct IME text input, external keyboard/mouse, picture-in-picture and a foreground service, on phones and tablets alike.
- **Unattended access**: on Windows it installs as a system service and works before login, on the lock screen, and at UAC prompts.

## Platforms and downloads

Windows and Android are the released versions, available from [Releases](https://github.com/MarushiruDonato/GGYC/releases). The Mac version has no installer yet; the source is in this repository for developers who want to build it themselves.

| Platform | Controller | Host | File transfer | Requirements | Status |
| --- | :---: | :---: | :---: | --- | --- |
| Windows | Yes | Yes | Yes | Windows 10 / 11 x64; the host needs a GPU with hardware encoding | Primary platform |
| macOS | From source | From source | From source | Apple silicon | Not released; build it yourself |
| Android | Yes | No | Yes | Android 8.0+, ARM64 | Preview |
| iOS / iPadOS | From source | No | From source | iOS / iPadOS 26.1+ | Development preview, not released; build it yourself on a Mac |

The Windows installer is not code-signed yet, so SmartScreen may show a warning. Installation notes for Windows and Android are in the [usage guide](docs/usage.en.md); Mac build and permission notes are in the [macOS notes](docs/macos.en.md); iOS build and install notes are in the [iOS notes](ios/README.md) (Chinese).

## Core capabilities

- **Remote control**: multiple monitors, view-only mode, system audio, Unicode text input. A Windows controller can connect to several devices at once; a host accepts up to 4 controllers simultaneously.
- **Cursor and clipboard**: recent desktop builds sync the remote cursor separately. Paired devices sync text and image clipboard; only metadata is sent on copy, the content is fetched on paste.
- **File transfer**: two-way file and folder transfer between Windows PCs and between Android and Windows, without opening the remote screen. Task queue, pause, resume, integrity checking and adaptive zstd compression; when a remote session is running at the same time, file traffic yields to the video.
- **Unattended access**: on Windows it installs as a system service and works before login, on the lock screen, and at UAC prompts. If capture or encoding breaks after a GPU driver change, it tries to recover and reconnect paired devices automatically.

<p align="center">
  <img src="assets/screenshots/file-transfer.webp" width="100%" alt="File transfer on Windows and Android">
</p>

## Low latency and weak-network design

Remote desktop latency is not just about the encoder. GG Remote optimizes every stage:

- **Hardware encode/decode end to end**: capture, encode, decode and display stay on the hardware as much as possible, with minimal format conversion and memory copies.
- **Encoding tuned for real time**: no B-frames, keyframes on demand, and resolution, frame rate and bitrate negotiated from device capability and network conditions.
- **Packet loss is not a freeze**: frames are sent in shards with redundant error correction and on-demand retransmission, so a few lost packets can be repaired without waiting for the next keyframe.
- **Bitrate that keeps up**: loss and actual throughput are monitored continuously, telling real congestion apart from occasional jitter, so bitrate drops when it must and recovers when it can.
- **No accumulated delay**: large frames are paced out, stale frames are dropped promptly, playback buffering follows the latency mode, and audio is clock-synced with video.

## Security and privacy

- **No account, no telemetry**: GG Remote requires no registration and collects no usage or behavior data.
- **No media relay**: video, audio, input, clipboard and files travel only over the direct connection between devices.
- **Authenticated connections**: paired devices recognize each other by device key; public direct connections also verify a certificate fingerprint and one-time secret exchanged over signaling. Unpaired LAN requests and temporary connections require confirmation on the host by default.
- **Least privilege**: file changes on Windows run with ordinary user permissions; the system service agent never handles file paths directly. The Mac source build shares the screen only by default; keyboard/mouse control and system audio are enabled separately.
- **Logs keep little private data**: diagnostic logs record no video, audio, keystrokes or clipboard content, and public IPs are masked. Logs stay on the device, with retention and size limits.

External services it still contacts: iroh public signaling for device discovery and connection negotiation, STUN servers for NAT probing, and GitHub Releases for update checks. None of them relay video, audio, input, clipboard or file content.

## Developer guide

GG Remote is written mainly in Rust, with a GPUI desktop interface. The repository is split into crates by responsibility:

| Directory | Responsibility |
| --- | --- |
| `app` | GPUI desktop UI, CLI entry point, Windows system service and session management |
| `peerlink` | Device identity, pairing, signaling, LAN discovery, NAT hole punching and direct channels |
| `stream-proto` | Session protocol, QUIC wrapper, sharding, FEC, retransmission, clipboard and cursor sync |
| `stream-host` | Host streaming state machine, bitrate control, redundancy and video recovery |
| `stream-client` | Controller playback, audio, input and session state machine |
| `media-win` | Windows capture, hardware encode/decode, input, display and clipboard |
| `media-mac` | Mac capture, VideoToolbox encode/decode, Metal display, input and clipboard |
| `file-transfer` | File browsing, transfer protocol, task queue, resume and verification |
| `file-session` | File connection and task session shared by desktop and Android |
| `android` | Android app, and the Rust native layer shared with iOS |
| `ios` | iOS / iPadOS app |
| `diag` / `netsim` / `native` | Diagnostic logging, weak-network simulation, custom GStreamer plugins and Mac native components |

Build entry points:

- Windows and macOS: see [Build from source](docs/building.en.md)
- Android: see the [Android notes](android/README.en.md)
- iOS: see the [iOS notes](ios/README.md) (Chinese); builds only on a Mac
- Mac update and remote recovery design: see [macOS update notes](docs/macos-updates.en.md)

The project includes unit tests for the protocol, bitrate control, file transfer and media pipeline, plus weak-network simulation and synthetic test patterns, so the streaming path can be verified without capturing a real desktop. Optimization is driven by experiment and measurement: prove the gain first, then change the code; only fix problems that actually occur.

## Known limitations

- Android and iOS are controller-only for now, with one remote session at a time.
- The Mac version has no official installer yet and must be built from source. Its host stops listening when the app quits; there is no pre-login service, background keep-alive or automatic update recovery yet.
- Clipboard sync works between paired Windows devices and the Mac source build, for text and images only; copying files themselves is not supported.
- File transfer requires both ends on a version that supports it, with hosting or screen sharing enabled. Deletions do not go to the Recycle Bin or Trash.
- Remote `Ctrl+Alt+Del` is not supported; a few global-hotkey tools that only accept physical keyboards may ignore remote keys.
- If NAT hole punching fails on both sides, there is no media relay fallback and the public connection will fail.

See the [usage guide](docs/usage.en.md) for full instructions and [troubleshooting](docs/troubleshooting.en.md) for common problems.

## License

GG Remote is licensed under [GPL-3.0-or-later](LICENSE). `native/screencap` and `native/amf` are derived from GStreamer code and licensed under the LGPL; see the `COPYING` files in those directories.

## Open source projects used

| Project | Purpose |
| :--- | :--- |
| [GStreamer](https://gstreamer.freedesktop.org/) | Windows media pipeline and hardware encode/decode |
| [GPUI](https://www.gpui.rs/), [gpui-kit](https://github.com/longbridge/gpui-kit) | Desktop interface |
| [iroh](https://github.com/n0-computer/iroh) | Device identity, discovery and connection negotiation |
| [quinn](https://github.com/quinn-rs/quinn), [rustls](https://github.com/rustls/rustls) | QUIC transport and encryption |
| [tokio](https://tokio.rs/) | Async runtime |
| [Opus](https://opus-codec.org/) | Audio encoding |
| [AMD AMF](https://github.com/GPUOpen-LibrariesAndSDKs/AMF), [Intel VPL](https://github.com/intel/libvpl) | GPU hardware encoding |
| [Inno Setup](https://jrsoftware.org/isinfo.php) | Windows installer |

See [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt) for the full list and license texts.
