//! `ggyc.exe`：窗口程序版本的入口（Windows 上不会附带黑色命令行窗口）。
//! 双击、开始菜单、开机自启、计划任务、安装包都启动它。在终端里运行子命令看输出请用 `ggyc-cli`。

#![windows_subsystem = "windows"]

fn main() -> anyhow::Result<()> {
    app::run()
}
