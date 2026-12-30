# 从源码构建 GG远程

简体中文 · [English](building.en.md)

## Windows

需要 Visual Studio 2022 生成工具、CMake 和 Rust 的 MSVC 工具链。GStreamer 由脚本下载到仓库内，无需系统级安装。

```powershell
rustup override set stable-x86_64-pc-windows-msvc
.\scripts\fetch-gstreamer.ps1
.\native\build.ps1
cargo build --release -p app
```

工具链 override 和 GStreamer 拉取通常只需执行一次。产物是 `target\release\ggyc.exe` 和 `ggyc-cli.exe`。开发时推荐用 `.\scripts\run-gui.ps1` 启动（会通过 Cargo 构建并运行）；直接运行产物时需把 `third_party\gstreamer\bin` 加入 `PATH`。

制作安装包还需要 PowerShell 7（系统自带的 Windows PowerShell 5.1 会报语法错误）、Python、Inno Setup 6 和 `objdump`（可在 PATH 中或 MSYS2 默认位置）。安装包脚本不会自动拉取 GStreamer 或编译自建插件，需先完成上面的前三步，并预先生成 `THIRD-PARTY-NOTICES.txt`。

```powershell
.\scripts\build-installer.ps1
```

产物为 `target\installer\GGYC-Setup-<版本>.exe`。

## Android

见 [Android 说明](../android/README.md)，可独立编译。

## macOS（未发布）

需要 Xcode、Rust stable、Python 3 和 `pkg-config`。脚本会校验并解包官方 GStreamer 1.28.7 到 `target/mac-gstreamer`，构建本机架构的应用，并检查签名和媒体插件。

```bash
bash scripts/build-mac.sh
```

产物为 `dist/GGYC-macOS-arm64.pkg`（Intel 构建为 `x86_64`），SHA-256 输出到终端；可用 `GGYC_MAC_DIST_DIR` 指定输出目录。应用自带媒体库，安装后的命令行入口是 `/Applications/GG远程.app/Contents/MacOS/ggyc`。

没有配置签名时应用使用临时签名，安装包默认未签名、未公证；脚本不做公证，对外分发需另行设置签名身份并完成公证。经常在本机更新时，可使用固定的[本机开发签名](macos-updates.md#本机开发签名)，减少重新授权。

加 `--test` 会在临时目录里用包内应用验证配对、重连、编解码与上屏和 Opus 传输，只使用合成内容，无需录屏权限，也不会安装到本机；但仍会构建并替换 `dist` 中的同名安装包。需要可用的图形桌面和带 VideoToolbox、libx264、libx265 的 FFmpeg。

```bash
bash scripts/build-mac.sh --test
```

Mac 命令行被控端可用 `ggyc host`，仅允许已配对设备观看、不注入键鼠；`--system-audio` 允许接收系统声音。开发时请使用独立的 `GGYC_HOME`，避免与正在运行的图形界面共用同一身份。
