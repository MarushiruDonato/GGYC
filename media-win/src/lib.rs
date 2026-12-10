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
pub mod client;
pub mod cursor;
pub mod decoder;
pub mod displays;
pub mod gpus;
pub mod input;
mod layered;
pub mod overlay;
pub mod probe;

pub use capture::{EncoderVendor, WinCapturePipeline, WinPipelineFactory};
pub use client::{WinSessionHandle, WinVideoSink};
pub use overlay::{ConnectStep, SessionStage, SessionWindowEvent};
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

/// 控制端用的 GStreamer 初始化：只用官方插件（解析、D3D11 解码和上屏、Opus、WASAPI），不需要自建插件。
///
/// 程序旁边有 `gst-plugins` 目录时（免安装包），只从那里加载插件，这样目标机器不用安装 GStreamer。
pub fn init_gstreamer_client() -> Result<()> {
    use_bundled_plugins();
    gstreamer::init().context("GStreamer 初始化失败")
}

/// 程序旁边有 `gst-plugins` 目录时（免安装包），让 GStreamer 只从那里找官方插件。要在 GStreamer 初始化之前调用。
fn use_bundled_plugins() {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let bundled = dir.join("gst-plugins");
        if bundled.is_dir() {
            // 注册表缓存放到临时目录，不和系统安装的 GStreamer 混用
            unsafe {
                std::env::set_var("GST_PLUGIN_SYSTEM_PATH_1_0", &bundled);
                std::env::remove_var("GST_PLUGIN_PATH_1_0");
                std::env::remove_var("GST_PLUGIN_PATH");
                std::env::set_var("GST_REGISTRY_1_0", std::env::temp_dir().join("ggyc-gst-registry.bin"));
            }
        }
    }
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

    // 免安装包里官方插件在程序旁边的 gst-plugins 目录，目标机器不用安装 GStreamer
    use_bundled_plugins();
    gstreamer::init().context("GStreamer 初始化失败")?;

    let registry = gstreamer::Registry::get();
    for (plugin_name, dll_name) in CUSTOM_PLUGINS {
        // 采集插件必须有；AMF 编码插件在没有 AMD 显卡的机器上可能加载不了，那就看有没有别的编码器
        let required = plugin_name == "lanscreencap";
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

        let loaded = gstreamer::Plugin::load_file(&dll_canon)
            .with_context(|| format!("加载插件失败 {}", dll_canon.display()))
            .and_then(|plugin| {
                registry.add_plugin(&plugin).with_context(|| format!("注册插件失败 {plugin_name}"))
            });
        match loaded {
            Ok(()) => {}
            Err(err) if required => return Err(err),
            Err(err) => diag::log!("media-win: {plugin_name} not loaded (expected without an AMD GPU): {err:#}"),
        }
    }

    // 校验关键元素确实来自自建插件（官方包自带未打补丁的 amfcodec，首帧延迟约 17 ms）。
    // AMF 插件只在有 AMD 显卡时才注册元素；没有的话改用 NVIDIA 的官方编码插件。
    let mut checks = vec![("lanscreencapsrc", "gstlanscreencap.dll")];
    match capture::EncoderVendor::detect() {
        Some(capture::EncoderVendor::Amf) => checks.push(("amfh264enc", "gstamfcodec.dll")),
        Some(
            capture::EncoderVendor::Nvidia | capture::EncoderVendor::Qsv | capture::EncoderVendor::MediaFoundation,
        ) => {}
        None => bail!("这台机器上没有可用的硬件编码器：当主机需要能硬件编码的显卡（含核显），并装好显卡驱动"),
    }
    for (factory_name, dll_name) in checks {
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

/// 确认采集元素和编码元素都能找到，返回各自所属插件的路径。
pub fn verify_plugins_loaded() -> Result<(PathBuf, PathBuf)> {
    let screencap = plugin_filename_for_factory("lanscreencapsrc")?;
    let encoder = match capture::EncoderVendor::detect() {
        Some(capture::EncoderVendor::Nvidia) => plugin_filename_for_factory("nvd3d11h264enc")?,
        Some(capture::EncoderVendor::Qsv) => plugin_filename_for_factory("qsvh264enc")?,
        Some(capture::EncoderVendor::MediaFoundation) => plugin_filename_for_factory("mfh264enc")?,
        _ => plugin_filename_for_factory("amfh264enc")?,
    };
    Ok((screencap, encoder))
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
