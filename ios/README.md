# GG远程 iOS 主控端

iPhone 和 iPad 可以通过 GG远程连接 Windows 和 Mac。当前是开发预览版，只能控制别的电脑，不能被控制。需要 iOS / iPadOS 26.1 或更高版本。

界面和操作与 [Android 主控端](../android/README.md)基本一致，下面只写不同的地方。

## 使用

- 第一次查找局域网电脑时，系统会询问是否允许访问本地网络，需要允许。误点拒绝后，在「设置 › 隐私与安全性 › 本地网络」里重新打开。
- iPhone 上会话默认横屏，工具栏可以切到竖屏，竖屏时画面在上、触控板在下。iPad 跟随设备方向。
- 切到其他应用时自动进入画中画，可在设置里关闭，关闭后只继续播放声音。没有画中画也没有声音时，系统大约半分钟后会挂起应用，再回来时已配对的设备会自动重连。
- 外接键盘按物理键位直接发给电脑，⌘ 对应 Win。打开输入法时，外接键盘打字走 iOS 的输入法，快捷键和功能键仍直接发送。⌘Tab、⌘H 等由系统占用，发不过去。
- 外接鼠标和触控板可以移动、点击和滚动，指针位置就是远程画面里的位置。
- 听写长句时用「草稿」，确认无误再上屏。
- 暂不支持剪贴板同步和用音量键操作。

### 文件传输

- 从设备详情页或会话工具栏进入，对方版本支持时才显示。在会话里打开时，画面会先停下，关闭文件页后恢复。
- 系统只允许应用浏览自己的文件夹，所以「本机」一栏显示的是 GG远程 自己的文件夹，收到的文件也存在这里，在系统「文件」应用的「我的 iPhone / iPad › GG远程」里能看到。
- 发送相册里的照片、视频，或其他应用和 iCloud 里的文件，用「相册选图/视频」和「系统文件选择」。选中的文件会先复制一份，传完自动删除。
- 切到其他应用或锁屏后会接着传，进度显示在灵动岛和锁屏上，在那里停止就是暂停。系统不允许后台运行时只能再传几十秒，回到应用后会自动重连，点「继续」从断开的地方接着传。

## 构建

需要 Apple 芯片的 Mac、Xcode 27、Rust 和 xcodegen。

```sh
brew install xcodegen
rustup target add aarch64-apple-ios aarch64-apple-ios-sim
ios/scripts/generate.sh      # 生成 ios/GGYC.xcodeproj，改了 project.yml 或增删文件后重跑
open ios/GGYC.xcodeproj
```

构建时会自动编译 Rust 静态库。安装到真机前新建 `ios/Local.xcconfig`（不进仓库），写上自己的签名团队和包名：

```
DEVELOPMENT_TEAM = ABCDE12345
GGYC_BUNDLE_ID = com.example.ggyc
```

连接好设备后，在 Mac 桌面的终端里运行 `ios/scripts/install-device.sh`，会编译、签名并安装。通过 SSH 运行时读不到钥匙串，签名会失败。

免费 Apple 账号签名的应用 7 天后失效，需要重新安装。

如果提示 `CoreSimulator is out of date`，运行 `sudo xcodebuild -runFirstLaunch`。

## 结构

网络、配对、打洞、协议和丢包恢复都在 Rust 里，与 Android 共用 [android/native](../android/native)，iOS 通过 [ggyc.h](GGYC/Native/ggyc.h) 里的 C 接口调用。Swift 负责界面、VideoToolbox 解码、声音播放和输入。

| 目录 | 内容 |
| --- | --- |
| `GGYC/Native` | C 接口和 Swift 封装 |
| `GGYC/Media` | 视频解码与显示、Opus 解码与播放 |
| `GGYC/Input` | 手势识别、缩放计算、按键与指针换算 |
| `GGYC/Session` | 会话控制和会话界面 |
| `GGYC/Files` | 文件传输的控制、界面和后台续传 |
| `GGYC/Model`、`GGYC/Views` | 设备、设置和其余页面 |

## 测试

- 单元测试在 `GGYCTests`，可在 Xcode 里运行。
- `ios/scripts/test-host.sh` 启动一个只播放合成画面和声音的被控端，局域网部分只监听 `127.0.0.1:50780`，收到的键鼠事件打印出来，不会真的执行。已配对的设备还能和它传文件，读写的是 `~/Library/Caches/ggyc-ios-test/home`。在模拟器的「连接 › 手动输入 IP」里填这个地址即可。加 `--pair` 会生成配对码。
- 调试版支持用启动参数直接进入某个页面或会话，见 `GGYC/DebugLaunch.swift`。
