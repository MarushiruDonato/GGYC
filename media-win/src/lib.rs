//! Windows 媒体与输入后端：GStreamer MSVC 初始化、显示器枚举、桌面采集编码与本机硬解辅助。
#![cfg(windows)]

#[cfg(not(target_env = "msvc"))]
compile_error!(
    "GGYC 在 Windows 上只支持 MSVC 工具链：请在仓库目录执行 `rustup override set stable-x86_64-pc-windows-msvc`"
);

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use gstreamer::prelude::*;

pub mod audio;
pub mod capture;
pub mod cursor;
pub mod decoder;
pub mod displays;
pub mod input;

pub use capture::{WinCapturePipeline, WinPipelineFactory};
pub use decoder::WinVideoDecoder;
pub use displays::{display_layout_fingerprint, enumerate_monitors};
pub use input::WinInputInjector;

const CUSTOM_PLUGINS: [(&str, &str); 2] = [
    ("lanscreencap", "gstlanscreencap.dll"),
    ("amfcodec", "gstamfcodec.dll"),
];

/// 把进程设为"每显示器 DPI 感知"。主机启动时调用一次。
///
/// 不设的话系统会按缩放比例给出虚拟化的坐标：显示器尺寸、光标位图大小和采集到的画面对不上，
/// 远程鼠标定位和本地绘制的光标大小都会有偏差（多显示器缩放比例不同时更明显）。
pub fn init_dpi_awareness() {
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // 已经设置过（或由清单指定）时会失败，忽略即可
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// 初始化 GStreamer，并确保从 `plugin_dir` 加载自建的 `lanscreencap` 和打过补丁的 `amfcodec`。
///
/// GStreamer 官方包自带未打补丁的 `gstamfcodec.dll`；这里会先从注册表移除已有同名插件，
/// 再显式加载 `plugin_dir` 中的版本，保证 `amfh264enc` / `amfh265enc` 指向自建插件。
///
/// 可以重复调用；内部加锁，多个线程同时调用时不会重复替换插件。
pub fn init_gstreamer(plugin_dir: &Path) -> Result<()> {
    static INIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let plugin_dir = std::fs::canonicalize(plugin_dir)
        .with_context(|| format!("找不到插件目录 {}", plugin_dir.display()))?;

    gstreamer::init().context("GStreamer 初始化失败")?;

    let registry = gstreamer::Registry::get();
    for (plugin_name, dll_name) in CUSTOM_PLUGINS {
        let dll_path = plugin_dir.join(dll_name);
        if !dll_path.is_file() {
            bail!("缺少自建 GStreamer 插件: {}", dll_path.display());
        }
        let dll_canon = std::fs::canonicalize(&dll_path)
            .with_context(|| format!("无法解析插件路径 {}", dll_path.display()))?;

        if let Some(existing) = registry.find_plugin(plugin_name) {
            let already_custom = existing
                .filename()
                .and_then(|p| std::fs::canonicalize(p).ok())
                .is_some_and(|p| p == dll_canon);
            if already_custom {
                continue;
            }
            registry.remove_plugin(&existing);
        }

        let plugin = gstreamer::Plugin::load_file(&dll_canon)
            .with_context(|| format!("加载插件失败 {}", dll_canon.display()))?;
        registry
            .add_plugin(&plugin)
            .with_context(|| format!("注册插件失败 {plugin_name}"))?;
    }

    // 校验关键元素确实来自自建插件（官方包自带未打补丁的 amfcodec，首帧延迟约 17 ms）
    for (factory_name, dll_name) in [
        ("lanscreencapsrc", "gstlanscreencap.dll"),
        ("amfh264enc", "gstamfcodec.dll"),
    ] {
        let actual = plugin_filename_for_factory(factory_name)?;
        let actual = std::fs::canonicalize(&actual).unwrap_or(actual);
        let expected = std::fs::canonicalize(plugin_dir.join(dll_name))?;
        if actual != expected {
            bail!(
                "{factory_name} 来自 {}，不是自建插件 {}",
                actual.display(),
                expected.display()
            );
        }
    }

    Ok(())
}

/// 确认 `lanscreencapsrc` 与 `amfh264enc` 均可在注册表中找到，并返回各自所属插件的路径。
pub fn verify_plugins_loaded() -> Result<(PathBuf, PathBuf)> {
    let screencap = plugin_filename_for_factory("lanscreencapsrc")?;
    let amf = plugin_filename_for_factory("amfh264enc")?;
    Ok((screencap, amf))
}

fn plugin_filename_for_factory(factory_name: &str) -> Result<PathBuf> {
    let factory = gstreamer::ElementFactory::find(factory_name)
        .with_context(|| format!("找不到 GStreamer 元素工厂: {factory_name}"))?;
    let plugin = factory
        .plugin()
        .with_context(|| format!("元素工厂 {factory_name} 没有关联的插件信息"))?;
    let filename = plugin
        .filename()
        .with_context(|| format!("插件 {} 没有文件路径", plugin.name()))?;
    Ok(filename)
}
