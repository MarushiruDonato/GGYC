<p align="center">
  <img src="assets/logo/logo-square.png" width="120" alt="GG远程">
</p>

<h1 align="center">GG远程（GGYC）</h1>

<p align="center">低延迟远程桌面，Windows 和 Mac 均可发起和接收连接。局域网直连，公网 P2P 打洞，不走中继，不需要账号。</p>

<p align="center">
  <img src="assets/screenshots/main.png" width="820" alt="GG远程主窗口">
</p>

## 特点

- **无账号**：两台设备用 8 位配对码建立信任，之后直接互连；临时协助用临时连接码，不保存设备。
- **不走中继**：公网连接靠 UDP 打洞建立直连，打不通就报错并给出网络诊断。
- **低延迟**：硬件编解码（AMD、NVIDIA、Intel、Apple VideoToolbox），H.264 / HEVC，最高 4K 144 fps，码率随网络自动调整。
- **完整的远程操作**：键鼠、多显示器切换，Windows 和 Mac 被控端都支持传送系统声音。
- **Windows 无人值守**：可装成系统服务，开机未登录、锁屏和 UAC 确认框下也能操作。
- **不收集任何数据**。

## 安装

### Windows

从 [Releases](../../releases) 下载 `GGYC-Setup-<版本>.exe` 并运行。需要 Windows 10 / 11（x64），被控端需要一张支持硬件编码的显卡。

安装包没有代码签名，Windows SmartScreen 可能会弹出提示。

### Mac（实验版）

双击 `GGYC-macOS-arm64.pkg`（Apple 芯片），按照系统安装器提示安装。首次安装后从“应用程序”打开 GG远程。局域网连接需允许访问本地网络。

更新时先结束远程会话，再运行新版安装包。安装器会整体替换 `/Applications/GG远程.app`，保留配对设备和设置。请保持应用的名称和安装位置不变。旧版 ZIP 解压到其他位置的副本需要自行移走，安装器不会搜索或删除这些文件。

如果当前用户已开启屏幕共享，更新完成后会尝试重新打开 GG远程。请确认录屏和辅助功能授权仍然有效。仅能通过 GG远程访问这台 Mac 时，请先准备另一种接入方式，避免升级中断后无法重连。

**在这台 Mac 上接受连接**

1. 进入“本机”，选择默认采集屏幕。开启“允许共享这台 Mac 的屏幕”，按系统提示授予录屏权限。如需手动授权，点“录屏权限”打开系统设置。若系统要求重新打开应用，请照做后再确认开关。
2. 默认仅共享画面。如需键鼠控制，打开“允许远程操作键鼠”，再到“系统设置 → 隐私与安全性 → 辅助功能”允许 GG远程。应用会记住开关并自动检查授权。只有两项都允许时才接受键鼠输入。控制权限改变时会断开现有连接，请在 Windows 端选择“远程控制”重新连接。
3. 如需在 Windows 上听到 Mac 的声音，在 Mac“本机”页或菜单栏的双 G 图标里勾选“共享系统声音”，并在 Windows 会话工具条里取消静音。该开关默认关闭，支持连接中切换。它只传输系统输出，不采集麦克风，并排除 GG远程 自己播放的声音。
4. 在 Windows 或另一台 Mac 上选择已配对设备，也可通过局域网 IP 或临时连接码连接。已配对设备可直接接入。未配对的局域网请求需要在本机确认，临时连接默认也需要确认。
5. “本机”会显示当前连接者。点“断开”可结束本次连接，关闭屏幕共享开关可停止接收新连接。锁屏会结束当前共享，重新连接需要先解锁。

**菜单栏与键鼠排查**

点击 Mac 顶部菜单栏的双 G 图标，可以显示主窗口、进入“本机与权限”、开关键鼠控制、打开辅助功能设置或断开当前连接。有设备接入时图标旁会出现圆点。默认点红色关闭按钮后继续运行，点菜单栏图标或 Dock 图标可恢复窗口。可以在“设置 → 常规”修改关窗行为。选择“退出 GG远程”会停止共享。

如果 Windows 连上后只能观看，请先看 Mac 菜单栏中的状态。

| 显示内容 | 处理方式 |
| --- | --- |
| 仅观看 · 键鼠控制已关闭 | 点击“开启键鼠控制”。 |
| 仅观看 · 请授权辅助功能 | 点击“辅助功能设置”，允许“应用程序”里的 GG远程。若系统要求重新打开，先从菜单退出再打开。 |
| 已允许键鼠控制 | Windows 端选择“远程控制”重新连接，等首帧显示后在画面内操作。 |

若要防止共享过程中因闲置而自动息屏，可以在“设置 → 常规”开启“共享期间保持屏幕唤醒”。它默认关闭，只在下一次真实桌面共享期间生效，断开后释放。手动锁屏仍会结束共享。

Mac 被控端使用 ScreenCaptureKit 和 VideoToolbox，支持 H.264 和可用时的 HEVC。控制端可以切换显示器，默认采集屏幕只决定初始选择。画面保持原比例，光标随画面传送。共享桌面需要可用显示器和已登录、已解锁的用户会话。

目标帧率是上限。桌面静止或视频本身只有 30 帧时，实际发送帧率可以低于目标。选择 60 帧及以上时，Mac 会从系统提供的新画面中按目标节奏选取最近一帧。高刷新率屏幕上，`coalesced` 会记录合并的候选画面数。

使用 4K HEVC 且目标帧率为 60 或更高时，Mac 会请求 VideoToolbox 优先保证编码速度，减少桌面恢复滚动时的延迟。相同码率下，复杂画面的细节可能略有损失。日志中的 `hevc_speed_priority=1` 表示编码器接受了请求，`0` 表示沿用默认策略。控制端的“低延迟”选项单独控制播放缓冲。

公网开流时，Mac 在未知带宽下先以不超过 3.2 Mbps 的码率发送，再根据收包反馈逐步提速。开流后如果画面变化很少，编码目标到 7.2 Mbps 时会等实际流量增加再继续上调。开始滚动后若补发包突然增多，Mac 会提前减速，避免新画面在队列里积压。局域网直连保留原有的起始码率和发送策略。

控制端会为少量在途的补发包留出往返时间。若仍需关键帧恢复画面，Mac 会按当前码率分散发送。默认按需产生关键帧，HEVC 最多间隔 1800 帧刷新一次，防止长时间播放时丢失参考帧。公网会提前安排一次较小的刷新。

排查卡顿时，持续滚动窗口数秒，对照被控 Mac 日志里的 `source_fps`（新画面）、`encoded_fps`（硬件编码输出）、`send_fps`（发送）和控制端的 `decode_fps`。如果新画面充足但控制端卡顿，可核对 `keys`、`max_key_bytes`（关键帧数和最大字节数）、`max_wait_ms`（最久排队时间）和 `stale_drop`（队列过期包数）。声音打开后应有 `audio: first Opus packet`，会话结束可核对 `audio_packets_sent`。

**用 Mac 连接其他电脑**

连接后，将鼠标移到画面顶部中央可展开工具条。也可以在设置里启用可左右拖动的小把手。工具条支持切屏、控制与仅观看切换、静音、Windows 特殊按键、全屏和断开。“画质”里可以调分辨率、帧率、编码、延迟和声音偏移。“信息”可以切换详细、精简或隐藏角标。已配对设备会分别记住角标、分辨率、帧率、画质和声音偏移。

会话中按 `Control + Option + Shift` 再加 `Z` 切换控制与观看，`S` 打开串流设置，`T` 固定或取消固定工具条，`F` 切换全屏，`Q` 断开。当前 Mac 版仅支持手动更新，见[更新与远程恢复设计](docs/macos-updates.md)。

## 使用

- **配对**：一台设备点“添加设备”显示配对码，另一台输入。配对后在设备列表里选中对方，点“远程控制”，不需要对方确认。
- **Windows 主控端**可以同时连接多台设备。保留当前会话窗口，回到主界面选择另一台设备，点“远程控制”或“仅观看”。每台设备有独立窗口，可从侧栏切回。键盘和快捷键只作用于前台会话，关闭或重连一个窗口不影响其他窗口。
- **Mac 主控端**目前一次只能打开一个会话窗口。要连接其他设备，请先关闭当前窗口。Windows 和 Mac 被控端同一时间都只接受一个控制方。
- **临时连接**：被控端把“本机”页的临时连接码告诉对方，对方在“临时连接”里输入。被控端需要在 30 秒内点允许。
- **局域网**：“局域网”页自动列出同网段的机器，也可以手动输入 IP。
- **连不上**：看“网络诊断”页。双方 NAT 都打不通时无法连接。

安装目录里的 `ggyc-cli.exe` 是命令行入口，用法见 `ggyc-cli --help`。

串流默认使用 UDP 50680，局域网发现使用 UDP 50681。Windows 安装包会添加防火墙规则。Mac 如提示是否允许传入连接，请按需允许。

### 已连接但没有画面

网络测试通过只表示连接可用。显卡驱动更新或重置后，被控端可能无法采集、编码，主控端也可能无法解码或显示。

- 等待首帧或画面恢复时，窗口会显示进度并暂停键鼠控制。Windows 主控端会在当前窗口重建播放管线，必要时尝试其他可用的解码显卡。
- Windows 被控端会先尝试恢复采集和编码。发现显卡标识已改变或连续恢复失败时，系统服务可以重新启动被控代理，两次自动重启至少间隔 120 秒。
- Mac 被控端在屏幕采集停止或权限被撤销时结束会话。请先检查 Mac 是否已解锁并允许录屏，然后重新连接。
- 代理重启后，主控只对已配对且能核对设备身份的连接自动重试，最多 3 次。临时连接和手填 IP 需要手动重连。若临时码已经轮换，请使用新码。
- 如需手动恢复，在**被控电脑**上以管理员身份打开 GG远程，右键系统托盘图标，选择“重启被控服务…”。此项仅在安装了系统服务时显示。重启会中断连入本机的会话，保留配对和设置。仅退出再打开主界面不会重启已安装的服务。

## 从源码构建

### macOS

安装 Xcode、Rust stable 和 Python 3。运行下列脚本会校验并解包官方 GStreamer 1.28.7 到项目的 `target` 目录，构建本机架构的应用，并检查签名和媒体插件。

```bash
bash scripts/build-mac.sh
```

默认只输出 `dist/GGYC-macOS-arm64.pkg`（Intel 构建为 `x86_64`），SHA-256 输出到终端。相同架构的后续构建在校验通过后替换同名安装包。可用 `GGYC_MAC_DIST_DIR` 指定输出目录。应用自带媒体库，安装后的命令行入口是 `/Applications/GG远程.app/Contents/MacOS/ggyc`。

没有配置签名时，应用使用临时签名。经常在同一台 Mac 上更新时，建议使用固定的[本机开发签名](docs/macos-updates.md#本机开发签名)，减少重新授权的情况。

本地开发签名只用于应用。默认安装包未签名、未公证。对外分发时分别设置 `GGYC_SIGN_IDENTITY`（Developer ID Application）和 `GGYC_INSTALLER_SIGN_IDENTITY`（Developer ID Installer），再对安装包进行公证并装订公证票据。

加 `--test` 可在临时目录里用包内的应用验证配对、重连、编解码与上屏，也会测试高刷新率下的帧调度、按需关键帧、HEVC 长码流逐帧解码和 Opus 传输。需要可用的图形桌面和带 VideoToolbox、libx264、libx265 的 FFmpeg。测试只使用合成内容和临时配对身份，无需录屏权限，也不会安装到本机。

```bash
bash scripts/build-mac.sh --test
```

单独启动 Mac 命令行被控端可用 `ggyc host`。共享桌面仅允许已配对设备观看，不注入键鼠。加上 `--system-audio` 可允许接收系统声音。使用 `ggyc host --source test --bind 127.0.0.1:50680 --no-p2p` 可在本机生成合成测试图，测试图禁止采集真实声音。开发时请使用独立的 `GGYC_HOME`，避免与正在运行的图形界面共用同一身份。

### Windows

需要 Visual Studio 2022 生成工具、CMake 和 Rust 的 MSVC 工具链。GStreamer 不用另外安装。

```powershell
rustup override set stable-x86_64-pc-windows-msvc
```

```powershell
.\scripts\fetch-gstreamer.ps1
```

```powershell
.\native\build.ps1
```

```powershell
cargo build --release -p app
```

依次是：设置工具链（只需一次）、把 GStreamer 1.28.7 下载到 `third_party\gstreamer`（只需一次）、编译两个自建 GStreamer 插件、编译主程序。产物是 `target\release\ggyc.exe` 和 `ggyc-cli.exe`。

直接运行这两个程序前要把 `third_party\gstreamer\bin` 加进 `PATH`，用脚本启动则不需要：

```powershell
.\scripts\run-gui.ps1
```

制作安装包还需要 Python、Inno Setup 6 和 MSYS2 的 `objdump`：

```powershell
.\scripts\build-installer.ps1
```

## 已知限制

- Mac 被控端退出应用后停止监听。当前没有登录前服务、后台保活或自动更新恢复。签名身份变化时 macOS 可能要求重新授权，远程更新前请先准备其他接入方式。
- 不支持文件传输、剪贴板同步和远程 `Ctrl+Alt+Del`。
- 少数只认物理键盘的全局热键软件不响应远程按键。

## 许可证

GG远程按 [GPL-3.0-or-later](LICENSE) 授权。`native/screencap` 和 `native/amf` 改自 GStreamer 的代码，按 LGPL 授权，见各自目录下的 `COPYING`。

## 用到的开源项目

| 项目 | 用途 |
| :--- | :--- |
| [GStreamer](https://gstreamer.freedesktop.org/) | 媒体管线和硬件编解码 |
| [GPUI](https://www.gpui.rs/)、[gpui-kit](https://github.com/longbridge/gpui-kit) | 桌面界面 |
| [iroh](https://github.com/n0-computer/iroh) | 公网连接的信令和设备身份 |
| [quinn](https://github.com/quinn-rs/quinn)、[rustls](https://github.com/rustls/rustls) | QUIC 传输和加密 |
| [tokio](https://tokio.rs/) | 异步运行时 |
| [Opus](https://opus-codec.org/) | 声音编码 |
| [AMD AMF](https://github.com/GPUOpen-LibrariesAndSDKs/AMF)、[Intel VPL](https://github.com/intel/libvpl) | 显卡硬件编码 |
| [Inno Setup](https://jrsoftware.org/isinfo.php) | 安装包 |

完整清单和许可证全文见 [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt)。
