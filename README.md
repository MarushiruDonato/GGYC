<p align="center">
  <img src="assets/logo/logo-square.png" width="120" alt="GG远程">
</p>

<h1 align="center">GG远程（GGYC）</h1>

<p align="center">低延迟的 Windows 远程桌面。局域网直连，公网 P2P 打洞，无需账号。</p>

<p align="center">
  <img src="assets/screenshots/main.png" width="820" alt="GG远程主窗口">
</p>

## 特点

- **无账号**：两台设备用 8 位配对码建立信任，之后直接互连；临时协助用临时连接码，不保存设备。
- **音视频和输入只走直连**。设备发现与连接协商可能使用 iroh 公共信令中继。公网打洞失败时提供网络诊断。
- **低延迟**：硬件编解码（AMD、NVIDIA、Intel），H.264 / HEVC，最高 4K 144 fps，码率随网络自动调整。
- **完整的远程操作**：键鼠、系统声音、多显示器切换。
- **无人值守**：可装成系统服务，开机未登录、锁屏和 UAC 确认框下也能操作。
- **不收集任何数据**。

## 安装

**Android 主控端（开发预览）**  可用手机或平板配对、观看和操作 Windows 电脑。支持 Android 8.0 及以上的 ARM64、x86_64 设备。构建、安装和触控手势见 [Android 说明](android/README.md)。

### Windows 桌面端

从 [Releases](../../releases) 下载 `GGYC-Setup-<版本>.exe` 并运行。需要 Windows 10 / 11（x64），被控端需要一张支持硬件编码的显卡。

安装包没有代码签名，Windows SmartScreen 可能会弹出提示。

## 使用

- **配对**：一台设备点“添加设备”显示配对码，另一台输入。配对后在设备列表里选中对方，点“远程控制”，不需要对方确认。
- Windows 主控端要**同时连接多台设备**，保留当前会话窗口，回到主界面选择另一台设备，点“远程控制”或“仅观看”。每台设备有独立窗口，可从侧栏切回。键盘和快捷键只作用于前台会话，关闭或重连一个窗口不影响其他窗口。每台被控机同一时间仍只接受一个控制方。
- **临时连接**：被控端把“本机”页的临时连接码告诉对方，对方在“临时连接”里输入。被控端需要在 30 秒内点允许。
- **局域网**：“局域网”页自动列出同网段的机器，也可以手动输入 IP。
- **连不上**：看“网络诊断”页。双方 NAT 都打不通时无法连接。

安装目录里的 `ggyc-cli.exe` 是命令行入口，用法见 `ggyc-cli --help`。

串流使用 UDP 50680，局域网发现使用 UDP 50681，安装包会自动添加防火墙规则。

### 设备状态与断开后重新连接

以下行为适用于本分支构建。建议主控和 Windows 被控端一起更新。安装了系统服务时，负责接入的是服务代理。

- 设备页在前台自动复查，显示空闲、忙碌、测速中或需重新配对。一次未收到回复会先复查。暂不可达、旧版状态未知时仍可以尝试连接。“上次”延迟来自上一次成功会话。
- 新版设备在下次成功查询时可明确告知“对方已取消配对”。本机保留设备记录和预设，可在详情页重新配对。单纯缺少记录、断网或设备关机不会显示对方已移除。旧版本可能只能提示“需重新配对”。
- 局域网列表只展示其他设备。本机的用户身份、服务身份以及来自本机网卡和回环地址的回复会被过滤，同名的其他电脑仍能显示。
- 连接已配对设备时优先尝试局域网，核对设备身份，失败后继续用原来的信令和打洞流程。广播中的设备名和地址只用来找候选主机。手动输入 IP、临时码和网络测试保持原有流程。
- 控制流正常结束时被控端开始清理。业务心跳中断约 2 秒先暂停推流，10 秒仍未恢复则结束会话，清理完成后可重新接入。Android 退回设备列表会保留会话，需点“断开连接”才主动结束。

### 已连接但没有画面

网络测试通过只表示连接可用。显卡驱动更新或重置后，被控端可能无法采集、编码，主控端也可能无法解码或显示。

- 等待首帧或画面恢复时，窗口会显示进度并暂停键鼠控制。主控会在当前窗口重建播放管线，必要时尝试其他可用的解码显卡。
- 被控端会先尝试恢复采集和编码。发现显卡标识已改变或连续恢复失败时，系统服务可以重新启动被控代理，两次自动重启至少间隔 120 秒。
- 代理重启后，主控只对已配对且能核对设备身份的连接自动重试，最多 3 次。临时连接和手填 IP 需要手动重连。若临时码已经轮换，请使用新码。
- 如需手动恢复，在**被控电脑**上以管理员身份打开 GG远程，右键系统托盘图标，选择“重启被控服务…”。此项仅在安装了系统服务时显示。重启会中断连入本机的会话，保留配对和设置。仅退出再打开主界面不会重启已安装的服务。

## 从源码构建

Android 工程位于 [android/](android/README.md)，可独立编译。下面是 Windows 桌面端的构建方法。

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

- 被控端支持 Windows。Android 目前只作主控，一次保持一个会话。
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
