<p align="center">
  <img src="assets/logo/logo-square.png" width="120" alt="GG远程">
</p>

<h1 align="center">GG远程（GGYC）</h1>

<p align="center"><strong>低延迟、点对点直连、无需账号的远程桌面与文件传输工具。</strong></p>

<p align="center">
  当前发布 Windows 与 Android 版本；Mac 和 iOS 版已有源码，可自行构建体验。<br>
  局域网直接连接，公网通过 NAT 打洞建立直连；画面、声音、键鼠、剪贴板和文件不经过媒体中继。
</p>

<p align="center">简体中文 · <a href="README.en.md">English</a></p>

<p align="center">
  <a href="https://github.com/MarushiruDonato/GGYC/releases">下载最新版本</a> ·
  <a href="docs/usage.md">使用说明</a> ·
  <a href="docs/macos.md">macOS 说明</a> ·
  <a href="docs/troubleshooting.md">故障排查</a> ·
  <a href="docs/building.md">从源码构建</a>
</p>

<p align="center">
  <img src="assets/screenshots/overview.webp" width="100%" alt="GG远程的 Windows 主窗口与 Android 设备页">
</p>

## 特点

- **P2P 连接**：画面流量、键鼠操作不走第三方中转，只在两台设备之间直连传输。
- **无账号，设备即身份**：8 位配对码建立信任，之后直接互连；临时协助用临时码，不保存设备。
- **快，且稳**：全链路硬件编解码，最高 4K 144 fps；丢包、抖动和带宽变化都有专门的恢复与码率控制。
- **不止远程画面**：键鼠、多显示器、系统声音、剪贴板，以及可断点续传的双向文件传输。
- **Android 主控**：触控手势、手机输入法直输、外接键鼠、画中画和前台服务，手机和平板都能操作电脑。
- **无人值守**：Windows 可装为系统服务，未登录、锁屏和 UAC 弹窗下也能操作。

## 平台与下载

当前正式发布的是 Windows 与 Android 版本，可从 [Releases](https://github.com/MarushiruDonato/GGYC/releases) 下载。Mac 版尚未发布安装包，仓库中已有源码，感兴趣的开发者可以自行构建体验。

| 平台 | 主控 | 被控 | 文件传输 | 系统要求 | 状态 |
| --- | :---: | :---: | :---: | --- | --- |
| Windows | 支持 | 支持 | 支持 | Windows 10 / 11 x64；被控端需要支持硬件编码的显卡 | 主要平台 |
| macOS | 源码支持 | 源码支持 | 源码支持 | Apple 芯片 | 未发布，需自行构建 |
| Android | 支持 | 不支持 | 支持 | Android 8.0 及以上 ARM64 设备 | 预览版 |
| iOS / iPadOS | 源码支持 | 不支持 | 源码支持 | iOS / iPadOS 26.1 及以上 | 开发预览，未发布，需在 Mac 上自行构建 |

Windows 安装包目前没有代码签名，SmartScreen 可能会弹出提示。Android 与 Windows 的安装说明见[使用说明](docs/usage.md)；Mac 自行构建与权限说明见 [macOS 说明](docs/macos.md)；iOS 的构建与安装见 [iOS 说明](ios/README.md)。

## 核心能力

- **远程控制**：多显示器切换、仅观看、系统声音、Unicode 文本输入；Windows 主控端可同时连接多台设备，被控端最多允许 4 台设备同时控制。
- **光标与剪贴板**：新版桌面端单独同步远端光标；已配对设备可同步文本和图片剪贴板，复制时只传元数据，粘贴时才传正文。
- **文件传输**：Windows 电脑之间、Android 与 Windows 之间可双向传输文件和文件夹，无需打开远程画面；支持任务队列、暂停、断点续传、完整性校验和 zstd 自适应压缩；与远程画面同时传输时，文件流量会主动给画面让路。
- **无人值守**：Windows 可安装为系统服务，在开机未登录、锁屏和 UAC 确认框下也能查看和操作；显卡驱动变化导致采集或编码失败时，会尝试自动恢复并重连已配对设备。

<p align="center">
  <img src="assets/screenshots/file-transfer.webp" width="100%" alt="Windows 与 Android 上的文件传输界面">
</p>

## 低延迟与弱网设计

远程桌面的延迟不只取决于编码器，GG远程在每一环都做了优化：

- **全链路硬件编解码**：采集、编码、解码、显示尽量走硬件，少做格式转换和内存拷贝。
- **为实时而设的编码**：不使用 B 帧，关键帧按需产生，分辨率、帧率和码率按设备能力与网络情况协商。
- **丢包不等于卡顿**：画面分片传输，带冗余纠错和按需重传，丢几个包也能补齐，不必等下一张关键帧。
- **码率跟得上网络**：持续监测丢包和实际速率，区分真拥塞和偶发抖动，码率该降就降、能升就升。
- **不积压延迟**：大帧分散发送，过期帧及时放弃，播放缓冲按延迟模式控制；声音与画面做时钟同步。

## 安全与隐私

- **无账号、无遥测**：GG远程 不要求注册账号，也不内置使用数据收集或行为上报。
- **数据不经媒体中继**：画面、声音、键鼠、剪贴板和文件只通过设备之间的直连通道传输。
- **连接经过认证**：已配对设备以设备密钥身份互认；公网直连通道还会校验经信令交换的证书指纹和一次性口令。未配对的局域网请求与临时连接默认需要在被控端确认。
- **权限最小化**：Windows 文件修改只使用普通用户权限，系统服务代理不直接处理文件路径；Mac 源码版默认只共享画面，键鼠控制和系统声音需要分别开启。
- **日志尽量不留隐私**：诊断日志不记录画面、声音、按键内容或剪贴板正文，公网 IP 会脱敏；日志只保存在本机，并有保留天数和容量上限。

仍会访问的外部服务包括：用于设备发现与连接协商的 iroh 公共信令、用于 NAT 探测的 STUN 服务器，以及用于检查新版本的 GitHub Releases。这些服务不会转发远程画面、声音、键鼠、剪贴板或文件内容。

## 开发者指南

GG远程 主要使用 Rust 开发，桌面界面基于 GPUI。仓库按职责拆分为多个 crate：

| 目录 | 职责 |
| --- | --- |
| `app` | GPUI 桌面界面、命令行入口、Windows 系统服务与会话管理 |
| `peerlink` | 设备身份、配对、信令、局域网发现、NAT 打洞与直连通道 |
| `stream-proto` | 会话协议、QUIC 封装、分片、FEC、重传、剪贴板与光标同步 |
| `stream-host` | 被控端串流状态机、码率控制、冗余与视频恢复 |
| `stream-client` | 主控端播放、声音、输入与会话状态机 |
| `media-win` | Windows 采集、硬件编解码、输入、显示与剪贴板 |
| `media-mac` | Mac 采集、VideoToolbox 编解码、Metal 显示、输入与剪贴板 |
| `file-transfer` | 文件浏览、传输协议、任务队列、续传与校验 |
| `file-session` | 桌面与 Android 共用的文件连接和任务会话 |
| `android` | Android 应用，以及与 iOS 共用的 Rust 原生层 |
| `ios` | iOS / iPadOS 应用 |
| `diag` / `netsim` / `native` | 诊断日志、弱网模拟、自建 GStreamer 插件及 Mac 原生组件 |

构建入口：

- Windows 与 macOS：见[从源码构建](docs/building.md)
- Android：见 [Android 说明](android/README.md)
- iOS：见 [iOS 说明](ios/README.md)，只能在 Mac 上编译
- Mac 更新与远程恢复设计：见 [macOS 更新说明](docs/macos-updates.md)

项目包含协议、码率控制、文件传输和媒体管线的单元测试，并提供弱网模拟与合成测试图，可在不采集真实桌面的情况下验证串流链路。优化以实验和实测为准：先证明有收益再改代码，只处理实际出现过的问题。

## 已知限制

- Android 和 iOS 目前只作主控端，一次保持一个远程会话。
- Mac 版尚未发布正式安装包，需自行从源码构建；其被控端退出应用后停止监听，目前没有登录前服务、后台保活或自动更新恢复。
- 剪贴板同步支持已配对的 Windows 设备及 Mac 源码版，内容限文本和图片，不支持直接复制文件本身。
- 文件传输要求两端更新到支持该功能的版本，并开启被控或屏幕共享；删除不进回收站或废纸篓。
- 不支持远程 `Ctrl+Alt+Del`；少数只认物理键盘的全局热键软件可能不响应远程按键。
- 双方 NAT 都无法打通时，没有媒体中继兜底，公网连接会失败。

更完整的操作说明见[使用说明](docs/usage.md)，常见问题见[故障排查](docs/troubleshooting.md)。

## 许可证

GG远程按 [GPL-3.0-or-later](LICENSE) 授权。`native/screencap` 和 `native/amf` 改自 GStreamer 的代码，按 LGPL 授权，见各自目录下的 `COPYING`。

## 用到的开源项目

| 项目 | 用途 |
| :--- | :--- |
| [GStreamer](https://gstreamer.freedesktop.org/) | Windows 媒体管线与硬件编解码 |
| [GPUI](https://www.gpui.rs/)、[gpui-kit](https://github.com/longbridge/gpui-kit) | 桌面界面 |
| [iroh](https://github.com/n0-computer/iroh) | 设备身份、发现与连接协商 |
| [quinn](https://github.com/quinn-rs/quinn)、[rustls](https://github.com/rustls/rustls) | QUIC 传输与加密 |
| [tokio](https://tokio.rs/) | 异步运行时 |
| [Opus](https://opus-codec.org/) | 声音编码 |
| [AMD AMF](https://github.com/GPUOpen-LibrariesAndSDKs/AMF)、[Intel VPL](https://github.com/intel/libvpl) | 显卡硬件编码 |
| [Inno Setup](https://jrsoftware.org/isinfo.php) | Windows 安装包 |

完整清单和许可证全文见 [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt)。
