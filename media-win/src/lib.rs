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
pub mod clipboard;
pub mod cursor;
pub mod decoder;
pub mod desktop;
pub mod displays;
pub mod gpus;
pub mod input;
mod layered;
mod overlay;
pub mod probe;

pub use capture::{EncoderVendor, WinCapturePipeline, WinPipelineFactory};
pub use client::{WinSessionHandle, WinVideoSink};
pub use overlay::{ConnectStep, SessionStage, SessionWindowEvent, StatsMode};
pub use stream_client::window::ShortcutPrefix;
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
/// 可重复调用。安装包的插件路径已由入口在起线程前设置，后续不更改环境。
pub fn init_gstreamer_client() -> Result<()> {
    gstreamer::init().context("GStreamer 初始化失败")
}

/// 准备 GStreamer 要用的环境变量（免安装包的插件目录、插件注册表缓存位置），整个进程只做一次。
///
/// # Safety
/// 只应在进程入口、启动其他线程和 GStreamer 之前调用，避免任何线程看到只配置了部分路径的环境。
pub unsafe fn prepare_gstreamer_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(use_bundled_plugins_once);
}

static STARTUP_ADAPTERS: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// 以本进程初始化插件时的显卡为基准。枚举失败时不能认定设备已变更。
pub fn changed_adapter_fingerprint() -> Option<String> {
    let baseline = STARTUP_ADAPTERS.get()?;
    let current = adapter_fingerprint();
    adapter_changed(baseline, &current).then_some(current)
}

fn adapter_changed(baseline: &str, current: &str) -> bool {
    baseline != "unknown" && current != "unknown" && baseline != current
}

fn use_bundled_plugins_once() {
    let startup = STARTUP_ADAPTERS.get_or_init(adapter_fingerprint);
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let bundled = dir.join("gst-plugins");
        if bundled.is_dir() {
            // 注册表缓存放到临时目录，不和系统安装的 GStreamer 混用
            let registry = registry_cache_path(&std::env::temp_dir(), startup);
            // SAFETY: 整个进程只执行一次（`Once`）；调用方应在起其他线程之前调用 `prepare_gstreamer_env`
            unsafe {
                std::env::set_var("GST_PLUGIN_SYSTEM_PATH_1_0", &bundled);
                std::env::remove_var("GST_PLUGIN_PATH_1_0");
                std::env::remove_var("GST_PLUGIN_PATH");
                std::env::set_var("GST_REGISTRY_1_0", &registry);
            }
            remove_stale_registry_caches(&std::env::temp_dir(), &registry);
            if !registry.exists() && std::env::var_os(SCAN_CHILD_ENV).is_none() {
                scan_plugins_in_child();
            }
        }
    }
}

/// 子进程里设了这个环境变量，就不再起子进程（不然会一直套下去）。
const SCAN_CHILD_ENV: &str = "GGYC_GST_SCAN_CHILD";

/// 在一个单独的进程里扫描插件、写好注册表缓存，本进程初始化时直接读缓存。
///
/// 扫描放到干净的子进程里做，不受本进程状态的影响。（以前以为图形界面进程扫出的缓存是坏的，
/// 2026-12-11 查明真正原因是读缓存启动时插件的加载顺序，见 `load_gpu_plugins_in_order`。）
fn scan_plugins_in_child() {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Ok(exe) = std::env::current_exe() else { return };
    let started = std::time::Instant::now();
    let child = std::process::Command::new(&exe)
        .arg("scan-gst-plugins")
        .env(SCAN_CHILD_ENV, "1")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(err) => {
            diag::warn!("media-win: cannot start plugin scan process, scanning in this process: {err}");
            return;
        }
    };
    // 正常一两秒；卡住的话最多等 60 秒，之后由本进程自己扫
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                diag::log!("media-win: plugin scan process finished in {} ms ({status})", started.elapsed().as_millis());
                return;
            }
            Ok(None) if started.elapsed() < std::time::Duration::from_secs(60) => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                diag::warn!("media-win: plugin scan process did not finish, scanning in this process");
                return;
            }
        }
    }
}

/// `scan-gst-plugins` 子命令：只初始化 GStreamer（扫描插件并写注册表缓存）就退出。
///
/// # Safety
/// 与 [`prepare_gstreamer_env`] 要求相同，仅在扫描子进程入口调用。
pub unsafe fn scan_gst_plugins() -> Result<()> {
    unsafe { prepare_gstreamer_env() };
    gstreamer::init().context("GStreamer 初始化失败")
}

/// 删掉当前用的插件注册表缓存，下次启动时重新扫描（NVENC 起不来时调用，见 `scan_plugins_in_child`）。
pub fn invalidate_registry_cache() {
    if let Some(path) = std::env::var_os("GST_REGISTRY_1_0") {
        match std::fs::remove_file(&path) {
            Ok(()) => diag::warn!("media-win: removed plugin cache {}, it will be rebuilt on next start", std::path::Path::new(&path).display()),
            Err(err) => diag::log!("media-win: could not remove plugin cache: {err}"),
        }
    }
}

/// 插件注册表缓存的文件名带上显卡列表的指纹。
///
/// NVIDIA 编码插件在扫描时把每个编码器绑到显卡的 LUID 上，这些信息会存进缓存。LUID 在重启、
/// 驱动重新加载、新装虚拟显示器（比如 UU 远程的）之后会变，而缓存不会自己失效：之后 NVENC
/// 在错的显卡上开会话，报 `NV_ENC_ERR_INVALID_VERSION`、`CUDA_ERROR_NO_DEVICE`，一直黑屏。
/// 显卡一变就换一个缓存文件，GStreamer 重新扫描一次（一两秒）。
fn registry_cache_path(dir: &Path, fingerprint: &str) -> std::path::PathBuf {
    dir.join(format!("ggyc-gst-registry-{fingerprint}.bin"))
}

/// 当前所有显卡（LUID、厂商、型号）的指纹；枚举失败时为 "unknown"。
fn adapter_fingerprint() -> String {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    let mut ids: Vec<(i32, u32, u32, u32)> = Vec::new();
    // SAFETY: 只调用 DXGI 的枚举和查询接口，返回的 COM 对象离开作用域时自动释放
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut i = 0;
            loop {
                let adapter = match factory.EnumAdapters1(i) {
                    Ok(adapter) => adapter,
                    Err(e) if e.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_NOT_FOUND => break,
                    Err(_) => return "unknown".into(),
                };
                let Ok(desc) = adapter.GetDesc1() else { return "unknown".into() };
                ids.push((desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart, desc.VendorId, desc.DeviceId));
                i += 1;
            }
        }
    }
    if ids.is_empty() {
        return "unknown".into();
    }
    fingerprint_of(&ids)
}

/// FNV-1a，结果在不同版本的程序之间也一样。
fn fingerprint_of(ids: &[(i32, u32, u32, u32)]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (high, low, vendor, device) in ids {
        for v in [*high as u32, *low, *vendor, *device] {
            for b in v.to_le_bytes() {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
    format!("{hash:016x}")
}

/// 删掉不再用的旧缓存（包括以前不带指纹的 `ggyc-gst-registry.bin`）。别的 GGYC 进程正在用的删不掉，忽略。
fn remove_stale_registry_caches(dir: &Path, current: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_ours = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("ggyc-gst-registry") && n.ends_with(".bin"));
        if is_ours && path != current {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// 初始化 GStreamer，并确保从 `plugin_dir` 加载自建的 `lanscreencap` 和打过补丁的 `amfcodec`。
///
/// GStreamer 官方包自带未打补丁的 `gstamfcodec.dll`；这里会先从注册表移除已有同名插件，
/// 再显式加载 `plugin_dir` 中的版本，保证 `amfh264enc` / `amfh265enc` 指向自建插件。
///
/// 可以重复调用；内部加锁，多个线程同时调用时不会重复替换插件。
/// 10 分钟里最多转这么多行 GStreamer 日志进诊断日志：出问题时管线每秒重建几次，不限的话会刷屏。
const GST_LOG_LINES_PER_WINDOW: u32 = 300;
const GST_LOG_WINDOW_SECS: u64 = 600;

/// 把 GStreamer 自己的警告和错误写进诊断日志（主机进程启动时开）。
///
/// 总线上的错误消息只有一句概括（比如采集元素只说“Failed to prepare capture object”），
/// 具体是哪一步、哪个 HRESULT 只在 GStreamer 的警告日志里。被控端在别人的机器上，平时不开 `GST_DEBUG`，
/// 不转进来就只能猜。2026-12-11 GUOSHUCHENG 以系统服务身份当被控端时采集起不来，就是缺这个。
/// 采集元素和 D3D11 设备的信息级日志也转进来（建设备时会写用的是哪块显卡）。重复调用无害。
pub fn forward_gst_warnings() {
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        static WINDOW: AtomicU64 = AtomicU64::new(0);
        static LINES: AtomicU32 = AtomicU32::new(0);
        static WARNINGS: AtomicU32 = AtomicU32::new(0);
        static ERRORS: AtomicU32 = AtomicU32::new(0);
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        gstreamer::log::set_active(true);
        gstreamer::log::set_default_threshold(gstreamer::DebugLevel::Warning);
        for name in ["lanscreencapsrc", "d3d11device"] {
            if let Some(cat) = gstreamer::DebugCategory::get(name) {
                cat.set_threshold(gstreamer::DebugLevel::Info);
            }
        }
        gstreamer::log::add_log_function(|cat, level, _file, function, line, object, message| {
            let start = START.get_or_init(std::time::Instant::now);
            let window = start.elapsed().as_secs() / GST_LOG_WINDOW_SECS;
            if WINDOW.swap(window, Ordering::Relaxed) != window {
                LINES.store(0, Ordering::Relaxed);
                WARNINGS.store(0, Ordering::Relaxed);
                ERRORS.store(0, Ordering::Relaxed);
            }
            let budget = match level {
                gstreamer::DebugLevel::Error => &ERRORS,
                gstreamer::DebugLevel::Warning => &WARNINGS,
                _ => &LINES,
            };
            let n = budget.fetch_add(1, Ordering::Relaxed);
            if n == GST_LOG_LINES_PER_WINDOW {
                diag::warn!("gst: too many GStreamer {level:?} log lines, muting until the next {GST_LOG_WINDOW_SECS} s window");
            }
            if n >= GST_LOG_LINES_PER_WINDOW {
                return;
            }
            let text = message.get().map(|m| m.to_string()).unwrap_or_default();
            let object = object.map(|o| format!(" <{o}>")).unwrap_or_default();
            diag::log!("gst: {level:?} {}{object} {function}:{line} {text}", cat.name());
        });
    });
}

/// 显卡相关的官方插件按固定顺序（和 GStreamer 扫描插件时一样，按名字排）先全部加载好。
///
/// 从注册表缓存启动时，插件是第一次用到才加载的，顺序取决于代码先碰哪个元素：枚举编码器时
/// 先碰到 NVIDIA 的，`nvcodec` 就排在 `mediafoundation`、`d3d12` 之前加载。2026-12-11 在
/// GUOSHUCHENG（3060 Laptop + Iris Xe，驱动 621.47）上实测：这种顺序下之后 NVENC 一律
/// `NV_ENC_ERR_INVALID_VERSION` + `CUDA_ERROR_NO_DEVICE`；同一进程里按名字顺序加载（现扫插件时
/// 就是这样）则一切正常。ffmpeg、gst-launch 都正常，只有读缓存启动的 GGYC 进程坏，
/// 以前“删缓存重扫就好了”也是这个原因（重扫的那次进程是按名字顺序加载的）。
fn load_gpu_plugins_in_order() {
    let started = std::time::Instant::now();
    for name in ["d3d11", "d3d12", "mediafoundation", "nvcodec", "qsv"] {
        if let Err(err) = gstreamer::Plugin::load_by_name(name) {
            diag::log!("media-win: plugin {name} not loaded: {err}");
        }
    }
    diag::log!("media-win: GPU plugins loaded in {} ms", started.elapsed().as_millis());
}

pub fn init_gstreamer(plugin_dir: &Path) -> Result<()> {
    static INIT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let plugin_dir = std::fs::canonicalize(plugin_dir)
        .with_context(|| format!("找不到插件目录 {}", plugin_dir.display()))?;

    // 免安装包里官方插件在程序旁边的 gst-plugins 目录，目标机器不用安装 GStreamer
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

    load_gpu_plugins_in_order();

    // 自建插件加载后再开：采集元素的日志类别是插件加载时才登记的
    forward_gst_warnings();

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

fn start_pipeline(pipeline: &gstreamer::Pipeline) -> anyhow::Result<()> {
    use gstreamer::{State, prelude::*};
    if let Err(err) = pipeline.set_state(State::Playing) {
        let _ = pipeline.set_state(State::Null);
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
fn test_plugin_dir() -> PathBuf {
    std::env::var_os("GGYC_GST_PLUGIN_DIR").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../native/build/plugins")
    })
}

#[cfg(test)]
mod registry_cache_tests {
    use super::*;

    #[test]
    fn fingerprint_changes_when_adapter_luid_changes() {
        assert!(!adapter_changed("unknown", "new"));
        assert!(!adapter_changed("old", "unknown"));
        assert!(!adapter_changed("same", "same"));
        assert!(adapter_changed("old", "new"));
        let before = fingerprint_of(&[(0, 0x1234, 0x10de, 0x2560), (0, 0x5678, 0x8086, 0x9a49)]);
        let after = fingerprint_of(&[(0, 0x9999, 0x10de, 0x2560), (0, 0x5678, 0x8086, 0x9a49)]);
        assert_ne!(before, after);
        assert_eq!(before, fingerprint_of(&[(0, 0x1234, 0x10de, 0x2560), (0, 0x5678, 0x8086, 0x9a49)]));
        assert_eq!(before.len(), 16);
    }

    #[test]
    fn stale_caches_are_removed_but_current_and_others_kept() {
        let dir = std::env::temp_dir().join(format!("ggyc-registry-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let current = registry_cache_path(&dir, "aaaa");
        for name in ["ggyc-gst-registry.bin", "ggyc-gst-registry-bbbb.bin", "other.bin"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::write(&current, b"x").unwrap();
        remove_stale_registry_caches(&dir, &current);
        let mut left: Vec<String> =
            std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["ggyc-gst-registry-aaaa.bin", "other.bin"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn this_machine_has_a_fingerprint() {
        assert_ne!(adapter_fingerprint(), "unknown");
    }
}
