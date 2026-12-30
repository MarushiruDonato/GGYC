# Building GG Remote from source

[简体中文](building.md) · English

## Windows

You need the Visual Studio 2022 build tools, CMake, and the Rust MSVC toolchain. GStreamer is downloaded into the repository by script; no system-wide install is needed.

```powershell
rustup override set stable-x86_64-pc-windows-msvc
.\scripts\fetch-gstreamer.ps1
.\native\build.ps1
cargo build --release -p app
```

The toolchain override and the GStreamer fetch normally only need to run once. The outputs are `target\release\ggyc.exe` and `ggyc-cli.exe`. For development, launching with `.\scripts\run-gui.ps1` is recommended (it builds and runs through Cargo). To run the outputs directly, add `third_party\gstreamer\bin` to `PATH`.

Building the installer additionally requires PowerShell 7 (the built-in Windows PowerShell 5.1 reports syntax errors), Python, Inno Setup 6, and `objdump` (on `PATH` or in the default MSYS2 location). The installer script does not fetch GStreamer or build the custom plugins automatically; complete the first three steps above first, and generate `THIRD-PARTY-NOTICES.txt` beforehand.

```powershell
.\scripts\build-installer.ps1
```

The output is `target\installer\GGYC-Setup-<version>.exe`.

## Android

See the [Android notes](../android/README.en.md); it builds independently.

## macOS (not released)

You need Xcode, Rust stable, Python 3, and `pkg-config`. The script verifies and unpacks the official GStreamer 1.28.7 into `target/mac-gstreamer`, builds the app for the local architecture, and checks the signature and media plugins.

```bash
bash scripts/build-mac.sh
```

The output is `dist/GGYC-macOS-arm64.pkg` (`x86_64` for Intel builds), with the SHA-256 printed to the terminal. Use `GGYC_MAC_DIST_DIR` to choose the output directory. The app bundles its media libraries; after installation the command-line entry point is `/Applications/GG远程.app/Contents/MacOS/ggyc`.

Without signing configured, the app uses an ad-hoc signature and the installer package is unsigned and not notarized by default. The script does not notarize; for distribution, set up a signing identity and notarize separately. If you update frequently on your own machine, a fixed [local development signature](macos-updates.en.md#local-development-signing) reduces re-authorization prompts.

Adding `--test` verifies pairing, reconnecting, encode/decode and display, and Opus transport with the packaged app in a temporary directory, using synthetic content only. It needs no screen recording permission and does not install anything locally, but it still builds and replaces the same-named package in `dist`. It requires a working graphical desktop and an FFmpeg with VideoToolbox, libx264 and libx265.

```bash
bash scripts/build-mac.sh --test
```

The Mac command-line host is `ggyc host`; it only lets paired devices watch and does not inject keyboard/mouse input. `--system-audio` allows receiving system audio. For development, use a separate `GGYC_HOME` so it does not share an identity with the running GUI.
