# GG远程 Android 主控端

手机、平板和折叠屏可以通过 GG远程连接 Windows 电脑。当前是开发预览版，包名为 `io.ggyc.android`。最低 Android 8.0（API 26），默认打包 `arm64-v8a` 和 `x86_64`。主界面跟随系统明暗模式，启动图标为柔光瓷白方案 A。

## 连接电脑

1. 在 Windows 上打开兼容版本的 GG远程，开启允许被控。只向信任的设备提供配对码或临时连接码。
2. 手机进入「设备 → 配对」。可以让电脑输入手机显示的短码，也可以点「输入对方配对码」填写电脑显示的 8 位短码。切到其他应用分享本机码时，后台监听最多保留 60 秒，短码本身仍按倒计时过期。未提交的对方码在切换应用时保留在内存中。配对成功后，设备会出现在列表中。
3. 进入设备详情，选择「远程控制」或「仅观看」。首次连接时，Android 13 及以上会询问是否允许通知。允许后可从通知栏返回画面或断开。
4. 同一局域网可用「连接 → 局域网」自动发现，或展开手动输入 IP。支持 IPv4、IPv6 和带端口的地址，例如 `192.0.2.10:50680`、`[2001:db8::1]:50680`。手填 IP 无法提前核对预期设备 ID，连接前请确认目标。
5. 一次性协助用「连接 → 临时连接」，输入对方的临时码。临时连接不会写入已配对设备。未配对的请求沿用 Windows 端的确认策略。

每次只保持一个会话。局域网发现使用 UDP 50681，手动地址默认端口为 UDP 50680。公网连接通过现有信令和 UDP 打洞建立直连，不提供媒体中继。遇到困难可在「诊断」检查信令、NAT 和 IPv6。设备详情内的「测速」分四阶段进行，会占用带宽，不能与串流同时进行，关闭后不保留结果。

## 手势与会话

连接成功后默认横屏，可将手机向左或向右横放。工具栏的旋转按钮可以切到竖屏，当前会话从后台恢复或自动重连时会保留手动选择。下次新连接仍默认横屏。

| 操作 | 方法 |
| --- | --- |
| 移动与点击 | 默认触控板。单指相对移动，轻点左键，双击后按住拖动，双指轻点右键 |
| 直触 | 在画面上直接定位，长按 400 毫秒触发右键 |
| 滚轮 | 双指同向上下或左右滑动，放大后仍可滚动。一次手势只控制一个方向的滚轮，抬手前不会变成缩放 |
| 缩放与平移 | 双指明显张开或合拢可在 1 至 4 倍之间缩放。放大后先让双指停留约 0.36 秒再拖动，可平移画面。仅观看时双指滑动直接平移 |
| 三指操作 | 三指轻点中键，三指双击复原缩放和平移 |
| 返回 | 横屏时从把手以外的左、右边缘向内滑。若有面板或键盘会先收起，外接鼠标捕获时先释放鼠标。全屏播放时第一次返回会提示，2 秒内再返回一次才回设备列表，保留后台会话 |
| 工具栏 | 点边缘青紫把手展开，拖动可停靠左、右、上边缘。可切换显示器、操控模式、键盘、组合键、声音、画质、角标、画中画和方向 |
| 软键盘 | 扩展栏单击修饰键作用于下一次按键，双击锁定，再点解除。可手动「释放全部按键」 |
| 性能角标 | 点击切换，长按后拖动至四角。隐藏后用工具栏仪表图标或画质面板重新显示 |
| 恢复和断开 | 在「设备」或「连接」页的后台会话卡片上，点「返回会话」继续操控，点「断开连接」直接结束会话。会话内仍可用工具栏确认断开，通知栏也有断开操作 |

- 保持后台连接时不再解码和显示视频，但电脑仍可能持续发送画面和声音。卡片显示最近一秒的视频接收速率，含视频纠错数据，不含音频及协议开销。需要停止串流时点「断开连接」。画中画会继续显示视频。
- 「设置 → 操控与手势 → 双指缩放」默认开启。关闭后立即复原捏合倍率和偏移，保留当前的适应屏幕、铺满或原始比例模式。远程控制时双指滑动只发送滚轮，双指轻点右键仍可用。
- 「虚拟按键振动反馈」默认开启。屏幕鼠标键、虚拟键与组合键每次操作反馈一次，组合键中的多个键不会分别振动。振动强度和可用性受系统触感设置影响，手机输入法自行控制它的按键反馈。两个开关都会记住，切回当前会话即可生效。
- 指针灵敏度、自然滚动、长按振动、音量键、外接键鼠直通和会话常亮也可在连接中调整。竖屏将画面与单手触控板分开。横屏打开键盘时保留文字大小，将指针附近的内容移到输入法上方。
- 视频优先使用 Android MediaCodec 硬件解码，可选择 H.264 / HEVC。可用格式、分辨率和帧率取决于双方设备。声音使用 MediaCodec 解码 Opus，再由 AudioTrack 播放。
- 已配对设备会记住分辨率、跟随模式、帧率、画质、音频偏移和性能角标。会话内临时切换编码、延迟模式或声音开关不会改写相应的连接预设。
- 切换网络时先保留现有直连。连接确实中断时，只有已配对、已验证身份且成功出过画面的会话会自动重试。每次中断最多重试 3 次，画面恢复后重新计数。临时码、手填 IP 和被控端主动结束的会话不会自动重连。
- 软键盘沿用现有 USB HID 键码协议，直接支持美式键盘 ASCII 字符。输入中文时，请用英文键盘配合远程 Windows 输入法。暂不支持剪贴板同步、文件传输或远程 Ctrl+Alt+Del。扫码入口等待桌面端二维码支持。

## 构建

从完整 GGYC 仓库打开 `android/` 作为 Android Studio 工程，或使用自带的 Gradle Wrapper。Android 构建只需共享 Rust 协议库，不依赖 Windows 桌面端的 GStreamer 及其插件。

| 组件 | 版本或要求 |
| --- | --- |
| JDK | 17 或更高，使用 Gradle 9.3.1 支持的版本。本次构建使用 JDK 25 |
| Android | SDK Platform 36、Build Tools 36.0.0、Platform Tools、NDK 30.0.16248370 |
| Gradle | Wrapper 9.3.1、Android Gradle Plugin 9.1.0、Compose 编译插件 2.2.10 |
| Rust | stable，Windows 上使用 MSVC 主机工具链，cargo-ndk 4.1.2 |
| Rust 目标 | `aarch64-linux-android`、`x86_64-linux-android` |

用 Android Studio SDK Manager 安装上表组件。将 SDK 目录配置到本机环境变量 `ANDROID_HOME` 或忽略版本控制的 `android/local.properties`。如果从 IDE 启动构建，请确认 IDE 的 PATH 能找到 cargo 和 cargo-ndk。首次构建需要访问 Google Maven、Maven Central、Gradle、Rust 依赖源以及 rustls 平台证书校验器的官方 Maven 存档。

在仓库根目录执行以下 PowerShell 命令。已安装的组件可以跳过。

```powershell
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --version 4.1.2 --locked
Set-Location android
.\gradlew.bat :app:assembleDebug
```

- 调试包生成在 `android/app/build/outputs/apk/debug/app-debug.apk`。在 `android/` 下可用 `adb -s 设备序列号 install -r app/build/outputs/apk/debug/app-debug.apk` 安装到指定测试设备。
- 只编译一种架构可以追加 `"-Pggyc.abis=arm64-v8a"` 或 `"-Pggyc.abis=x86_64"`。在 macOS / Linux 上用 `sh ./gradlew` 替代 `.\gradlew.bat`。
- `:app:assembleRelease` 生成未签名发布包。对外发布前需要维护者的正式签名和版本号管理。不要把密钥、密码或本机 SDK 路径放进仓库。
- Gradle 从仓库工作区读取版本号。构建原生库时使用 `cargo ndk -P 26` 与锁定的 Cargo 依赖，并从 Cargo.lock 读取 Android 系统证书校验组件的版本。无需手动复制动态库。

## 代码与安全边界

| 目录或文件 | 职责 |
| --- | --- |
| `app/src/main/java/io/ggyc/android/MainActivity.kt`、`MainModel.kt` | 设备、连接、诊断、设置。600dp 起使用侧栏与设备双栏 |
| `SessionActivity.kt`、`SessionController.kt`、`SessionService.kt` | 会话状态、前台服务、通知、画中画、网络切换及故障恢复 |
| `RemotePad.kt`、`TwoFingerGesture.kt`、`SideBackGesture.kt` | 触摸事件、滚轮与捏合判断、沉浸模式侧滑返回 |
| `Input.kt`、`RemoteKeyboard.kt` | 坐标与画面变换、外接键鼠、虚拟按键和组合键、振动反馈 |
| `VideoDecoder.kt`、`AnnexB.kt`、`OpusAudio.kt` | 视频参数集、Surface 输出及音频焦点。音视频分别在独立线程消费 |
| `native/src/bridge.rs`、`lib.rs` | JNI 命令、任务生命周期和直接字节缓冲区 |
| `native/src/network.rs`、`media.rs`、`report.rs` | 复用 peerlink、stream-client 与 stream-proto，负责认证、直连、限长媒体队列与诊断 |

Android 仅充当主控端。应用使用网络、网络状态、媒体播放前台服务和通知权限。没有手机录屏、无障碍服务、摄像头或麦克风权限。身份文件位于应用私有的 `noBackupFilesDir`，卸载后需要重新配对。已发现的设备必须通过预期身份核验，身份错误不会回退到手填地址。

进入后台、失焦、关闭键盘和重建画面时会释放按键。仅观看和首帧显示前的输入会在 Kotlin 和 Rust 两侧拦截。诊断页默认隐藏部分地址，「复制完整诊断」包含网络地址。本次日志只有状态摘要，需用户主动通过系统分享面板导出。临时连接码、按键和画面不写入分享日志。

## 验证

在仓库根目录运行 Rust 测试和 Android 检查。

```powershell
cargo test --locked -p ggyc-android -p peerlink -p stream-proto -p stream-client -p stream-host --lib
cargo clippy --locked -p ggyc-android --all-targets --no-deps -- -D warnings
Set-Location android
.\gradlew.bat :app:testDebugUnitTest :app:lintDebug :app:assembleDebug
```

启动专用模拟器后，可以在 `android/` 下运行 `.\gradlew.bat :app:connectedDebugAndroidTest`。该任务会在已连接设备上安装测试包，请使用独立的测试环境。Rust 回环测试使用临时身份和内存输入接收器，Android 手势测试同样不会向真实电脑注入按键。若要单独验证信令、临时码与打洞，可在仓库根目录运行 `cargo test --locked -p peerlink --test tunnel`，需要能访问信令和 STUN 服务。

### 已验证的环境

- Android 8.0 与 Android 16 的 x86_64 模拟器均完成安装和运行。端到端联调使用隔离的 Windows 测试进程和合成音视频，覆盖双向配对、拒绝未配对连接、手填地址、临时码、已配对直连、测速、H.264 / HEVC 切换、后台与重连。
- 0.1.2（构建 2）在上述模拟器上验证了默认横屏、侧滑返回、手势识别和虚拟按键反馈。Android 16 模拟器还通过合成串流验证了在同一会话内更改双指缩放和按键振动开关。
- 0.1.2（构建 3）在 Android 16 模拟器上验证了后台视频接收速率显示和返回横屏会话。点一次卡片上的「断开连接」后，Windows 测试端停止推流，Android 会话服务退出。
- 小米 15 上已覆盖安装 0.1.2（构建 2），冷启动用时 463 毫秒，手机安装文件的 SHA-256 与构建产物相同。
- 小米 15（Android 17、API 37、ARM64）上验证了 0.1.2（构建 1）调试版的安装和冷启动。一次实际会话中，系统依次记录了高通 H.264 1080p、H.264 4K 和 HEVC 4K 硬件解码。HEVC 的缓冲区计数采样约为 60 帧/秒，音频为 Opus 解码后 48 kHz 双声道播放。断开后前台会话服务和音频轨道停止，系统记录了解码器释放。
- 上述帧率取自手机的解码输出计数。不同主机和网络下的端到端时延、持续帧率、扬声器听感、蓝牙或 OTG 外设、跨运营商网络以及长时间功耗仍需分别验证。

本模块沿用仓库的 [GPL-3.0-or-later](../LICENSE) 许可。
