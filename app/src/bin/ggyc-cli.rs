//! `ggyc-cli.exe`：命令行程序版本的入口，在终端里跑 `host`、`connect`、`pair`、`doctor` 等子命令用。
//! 和 `ggyc.exe` 是同一份代码；不带参数时同样打开图形界面（自带的命令行窗口会被关掉）。

fn main() -> anyhow::Result<()> {
    app::run()
}
