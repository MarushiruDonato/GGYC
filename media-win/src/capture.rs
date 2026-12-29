//! Windows 事件驱动采集（lanscreencapsrc）+ 打过补丁的 AMF H.264 / HEVC 硬编码管线。

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread::JoinHandle,
    time::Instant,
};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use gstreamer::{self as gst, prelude::*};
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use stream_host::{
    CaptureApi, CaptureConfig, CaptureMode, CaptureSource, EncodedFrame, FrameGate, PipelineEvent,
    VideoPipeline, VideoPipelineFactory,
};
use stream_proto::{Codec, MonitorInfo, VideoProfile};
use tokio::sync::mpsc;

use crate::displays::{display_layout_fingerprint, enumerate_monitors, monitor_handle};

/// 向会话发送事件；通道满时每 2ms 重试一次，期间检查停止标记。
///
/// 不能用 `blocking_send`：会话拆除管线时，`Drop` 会 join 本线程，
/// 如果本线程正卡在已满的通道上，两边会互相等待。编码帧也不能直接丢弃（会破坏解码参考链），
/// 所以满了就等，直到被要求停止或接收端关闭。返回 false 表示应退出线程。
fn send_event(tx: &mpsc::Sender<PipelineEvent>, stop: &AtomicBool, mut ev: PipelineEvent) -> bool {
    loop {
        match tx.try_send(ev) {
            Ok(()) => return true,
            Err(mpsc::error::TrySendError::Closed(_)) => return false,
            Err(mpsc::error::TrySendError::Full(back)) => {
                if stop.load(Ordering::Relaxed) {
                    return false;
                }
                ev = back;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
    }
}

#[derive(Default)]
pub struct WinPipelineFactory;

impl VideoPipelineFactory for WinPipelineFactory {
    fn adapters_changed(&self) -> bool {
        crate::changed_adapter_fingerprint().is_some()
    }

    fn enumerate_monitors(&self) -> Vec<MonitorInfo> {
        enumerate_monitors()
    }

    fn encoder_gave_up(&self, id: &str) {
        // NVENC 打不开会话多半是插件缓存里登记的数据坏了（见 `crate::scan_plugins_in_child`），
        // 删掉缓存，下次启动重新扫；这次运行已经换到别的编码器了
        fallback_table().lock().unwrap_or_else(|e| e.into_inner()).retain(|_, cached| cached != id);
        if id.starts_with(EncoderVendor::Nvidia.id_prefix()) {
            crate::invalidate_registry_cache();
        }
    }

    fn supported_codecs(&self) -> Vec<Codec> {
        // 按自动选的那个编码器报；控制端换成不支持当前格式的编码器时，主机会退回自动
        EncoderChoice::auto().map_or_else(|| vec![Codec::H264], |c| c.codecs)
    }

    fn encoders(&self) -> Vec<stream_proto::EncoderOption> {
        available_encoders().iter().map(EncoderChoice::option).collect()
    }

    fn create_input_injector(&self) -> Option<Box<dyn stream_host::InputInjector>> {
        Some(Box::new(crate::input::WinInputInjector::new()))
    }

    fn audio_generation(&self) -> u64 {
        u64::from(crate::audio::playback_pid())
    }

    fn start_audio_capture(
        &self,
        tx: tokio::sync::mpsc::Sender<bytes::Bytes>,
        relay_playback: bool,
    ) -> Option<Box<dyn Send>> {
        match crate::audio::WinAudioCapture::start(tx, relay_playback) {
            Ok(capture) => Some(Box::new(capture)),
            Err(err) => {
                diag::warn!("host: 启动系统声音采集失败: {err:#}");
                None
            }
        }
    }

    fn supports_cursor_position(&self) -> bool {
        true
    }

    fn watch_cursor(
        &self,
        tx: tokio::sync::mpsc::Sender<stream_host::CursorUpdate>,
        position: Option<stream_host::CursorPositionSender>,
    ) -> Option<Box<dyn Send>> {
        Some(Box::new(crate::cursor::watch_cursor(tx, position)?))
    }

    fn create_clipboard_session(&self) -> Option<Box<dyn stream_host::HostClipboardSession>> {
        crate::clipboard::WinHostClipboardSession::start()
    }

    fn display_layout_fingerprint(&self) -> Vec<(isize, i32, i32, i32, i32)> {
        display_layout_fingerprint()
    }

    fn create(
        &self,
        config: &CaptureConfig,
        tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Box<dyn VideoPipeline>> {
        // 之前已经证明自动选的编码器采不了这块屏：直接用同显卡的
        let remembered = same_adapter_fallback(config, false);
        if let Some(id) = remembered.clone() {
            let cfg = CaptureConfig { encoder_id: Some(id), ..config.clone() };
            if let Ok(pipe) = WinCapturePipeline::start(&cfg, tx.clone()) {
                return Ok(Box::new(pipe));
            }
            remember_fallback(config.monitor_index, config.profile.codec, None);
        }
        match WinCapturePipeline::start(config, tx.clone()) {
            Ok(pipe) => Ok(Box::new(pipe)),
            Err(err) => {
                // 会话已经因为 WGC 用不了（系统服务里以 SYSTEM 运行时就可能不行）换成 DXGI 采集，
                // 自动选的编码器还是起不来：多半是显示器和编码器不在同一块显卡上、这台机器的驱动
                // 又不支持跨显卡交接（比如笔记本自带屏接在核显、编码用独显）。换驱动这块屏的显卡上的编码器再试一次
                let Some(id) = same_adapter_fallback(config, true).filter(|id| Some(id) != remembered.as_ref()) else {
                    return Err(err);
                };
                diag::warn!("capture: start failed with the auto encoder ({err:#}); retrying with {id} on the monitor's own GPU");
                let cfg = CaptureConfig { encoder_id: Some(id.clone()), ..config.clone() };
                match WinCapturePipeline::start(&cfg, tx) {
                    Ok(pipe) => {
                        remember_fallback(config.monitor_index, config.profile.codec, Some(id));
                        Ok(Box::new(pipe))
                    }
                    Err(retry_err) => {
                        remember_fallback(config.monitor_index, config.profile.codec, None);
                        Err(err.context(format!("换用同显卡的编码器 {id} 也失败: {retry_err:#}")))
                    }
                }
            }
        }
    }
}

/// 自动选编码器时，各显示器（按 HMONITOR）改用的同显卡编码器 id。
type FallbackTable = std::collections::HashMap<(u64, Codec), String>;

fn fallback_table() -> &'static std::sync::Mutex<FallbackTable> {
    static TABLE: std::sync::OnceLock<std::sync::Mutex<FallbackTable>> = std::sync::OnceLock::new();
    TABLE.get_or_init(Default::default)
}

fn target_monitor(monitor_index: i32) -> Option<u64> {
    // -1 是系统主屏，主屏排在序号 0
    monitor_handle(monitor_index.max(0))
}

/// 只对“自动选编码器、DXGI 桌面采集”有效：WGC 失败时会话先换 DXGI 采集、编码器不变（优先保住
/// 自动选的编码器，比如 NVENC），DXGI 也起不来才到这里换显卡。`probe` 为假时只查之前记下的；
/// 为真时找驱动目标显示器的显卡上的编码器（和自动选的是同一个时返回 None，换了也没用）。
fn same_adapter_fallback(config: &CaptureConfig, probe: bool) -> Option<String> {
    if config.encoder_id.is_some() || config.source != CaptureSource::Desktop || config.capture_api != CaptureApi::Dxgi {
        return None;
    }
    let hmonitor = target_monitor(config.monitor_index)?;
    if !probe {
        return fallback_table().lock().unwrap_or_else(|e| e.into_inner()).get(&(hmonitor, config.profile.codec)).cloned();
    }
    let alt = crate::gpus::encoder_on_monitor(hmonitor, config.profile.codec)?.id();
    (EncoderChoice::auto().map(|a| a.id()) != Some(alt.clone())).then_some(alt)
}

fn remember_fallback(monitor_index: i32, codec: Codec, id: Option<String>) {
    let Some(hmonitor) = target_monitor(monitor_index) else { return };
    let mut table = fallback_table().lock().unwrap_or_else(|e| e.into_inner());
    match id {
        Some(id) => {
            table.insert((hmonitor, codec), id);
        }
        None => {
            table.remove(&(hmonitor, codec));
        }
    }
}

pub use crate::gpus::EncoderVendor;
use crate::gpus::{EncoderChoice, available_encoders};

/// 限制编码器为小面积变化追求近乎无损的量化精度。画面复杂时仍可按码率把
/// QP 提到原有上限。显式指定更低的 --max-qp 时优先遵守它。
fn min_qp(max_qp: i32) -> i32 {
    max_qp.clamp(0, 20)
}

fn min_qp_names(vendor: EncoderVendor, encoder: &gst::Element) -> &'static [&'static str] {
    match vendor {
        EncoderVendor::Nvidia => &["qp-min-i", "qp-min-p"],
        // AMF H.264 和 Media Foundation 给所有帧设同一属性，AMF HEVC 分 I / P。
        EncoderVendor::Amf if encoder.find_property("min-qp").is_some() => &["min-qp"],
        EncoderVendor::Amf | EncoderVendor::Qsv => &["min-qp-i", "min-qp-p"],
        EncoderVendor::MediaFoundation => &["min-qp"],
    }
}

fn read_qp(encoder: &gst::Element, name: &str) -> Option<String> {
    if !encoder.find_property(name)?.flags().contains(gst::glib::ParamFlags::READABLE) {
        return None;
    }
    encoder.property_value(name).serialize().ok().map(|v| v.to_string())
}

fn configure_min_qp(vendor: EncoderVendor, encoder: &gst::Element, max_qp: i32) {
    let value = min_qp(max_qp).to_string();
    for &name in min_qp_names(vendor, encoder) {
        if read_qp(encoder, name).as_deref() != Some(&value) {
            set_encoder_option(encoder, name, &value);
        }
    }
}

/// 按编码接口设低延迟参数（AMF 的预设写在管线描述里）。
///
/// `smooth` 是控制端选了流畅模式：控制端攒着几十毫秒，编码器不必每帧都抢最快，
/// 换成同样不排队、但画质更稳的预设（NVIDIA 用 p3 + 低延迟调校，Intel 用均衡档，MF 速度画质各半）。
pub(crate) fn configure_encoder(
    vendor: EncoderVendor,
    encoder: &gst::Element,
    bitrate_kbps: u32,
    max_qp: i32,
    gop_size: i32,
    fps: u8,
    smooth: bool,
) {
    match vendor {
        EncoderVendor::Nvidia => configure_nvidia(encoder, bitrate_kbps, max_qp, gop_size, fps),
        EncoderVendor::Qsv => configure_qsv(encoder, bitrate_kbps, max_qp, gop_size),
        EncoderVendor::MediaFoundation => configure_mf(encoder, bitrate_kbps, max_qp, gop_size, fps),
        EncoderVendor::Amf => {}
    }
    if smooth {
        let presets: &[(&str, &str)] = match vendor {
            EncoderVendor::Nvidia => &[("preset", "p3"), ("tune", "low-latency")],
            EncoderVendor::Qsv => &[("target-usage", "4")],
            EncoderVendor::MediaFoundation => &[("quality-vs-speed", "50")],
            EncoderVendor::Amf => &[],
        };
        for (name, value) in presets {
            set_encoder_option(encoder, name, value);
        }
    }
    // 预设可能重置 QP 相关参数，最后再设。旧插件缺少属性时同样能启动。
    configure_min_qp(vendor, encoder, max_qp);
}

/// Intel QSV 编码器的低延迟设置。没有的属性会跳过。
fn configure_qsv(encoder: &gst::Element, bitrate_kbps: u32, max_qp: i32, gop_size: i32) {
    for (name, value) in [
        // 7 = 最快
        ("target-usage", "7"),
        ("low-latency", "true"),
        ("rate-control", "cbr"),
        ("b-frames", "0"),
        ("ref-frames", "1"),
    ] {
        set_encoder_option(encoder, name, value);
    }
    configure_qsv_rate(encoder, bitrate_kbps, max_qp, gop_size);
}

fn configure_qsv_rate(encoder: &gst::Element, bitrate_kbps: u32, max_qp: i32, gop_size: i32) {
    configure_qsv_bitrate(encoder, bitrate_kbps);
    for (name, value) in [
        ("gop-size", gop_size.to_string()),
        ("max-qp-i", max_qp.to_string()),
        ("max-qp-p", max_qp.to_string()),
    ] {
        set_encoder_option(encoder, name, &value);
    }
}

fn configure_qsv_bitrate(encoder: &gst::Element, bitrate_kbps: u32) {
    for (name, value) in [("bitrate", bitrate_kbps.to_string()), ("max-bitrate", bitrate_kbps.to_string())] {
        set_encoder_option(encoder, name, &value);
    }
}

/// Media Foundation 编码器的低延迟设置。各家驱动支持的属性不一样，没有的跳过。
fn configure_mf(encoder: &gst::Element, bitrate_kbps: u32, max_qp: i32, gop_size: i32, fps: u8) {
    for (name, value) in [
        ("low-latency", "true"),
        ("bframes", "0"),
        // 最快
        ("quality-vs-speed", "0"),
        ("ref", "1"),
    ] {
        set_encoder_option(encoder, name, value);
    }
    // 尽量不用 cbr：Media Foundation 的 cbr 会往码流里填充，静止画面也照样跑满码率。
    // HEVC 编码器只有 cbr 和按质量（不限码率）两种，只能用 cbr
    if !set_encoder_option(encoder, "rc-mode", "pcvbr") {
        set_encoder_option(encoder, "rc-mode", "cbr");
    }
    configure_mf_rate(encoder, bitrate_kbps, max_qp, gop_size, fps);
}

fn configure_mf_rate(encoder: &gst::Element, bitrate_kbps: u32, max_qp: i32, gop_size: i32, fps: u8) {
    configure_mf_bitrate(encoder, bitrate_kbps, fps);
    for (name, value) in [("gop-size", gop_size.to_string()), ("max-qp", max_qp.to_string())] {
        set_encoder_option(encoder, name, &value);
    }
}

fn configure_mf_bitrate(encoder: &gst::Element, bitrate_kbps: u32, fps: u8) {
    // 缓冲只留一帧的量（单位是字节），理由同 NVIDIA
    let vbv_bytes = (u64::from(bitrate_kbps) * 1000 / 8 / u64::from(fps.max(1))).max(1);
    for (name, value) in [
        ("bitrate", bitrate_kbps.to_string()),
        ("max-bitrate", bitrate_kbps.to_string()),
        ("vbv-buffer-size", vbv_bytes.to_string()),
    ] {
        set_encoder_option(encoder, name, &value);
    }
}

/// 给编码器设一个属性；这个版本的插件没有这个属性或者值不合法时只记日志，不让管线起不来。
///
/// 不同版本的插件、不同的显卡支持的属性不一样，宁可少设一个属性也不能崩。
pub(crate) fn set_encoder_option(encoder: &gst::Element, name: &str, value: &str) -> bool {
    let Some(pspec) = encoder.find_property(name) else {
        diag::log!("capture: encoder has no property {name}, skipping");
        return false;
    };
    // 整数超出这个编码器允许的范围时夹到边上（比如 Intel 的 gop-size 最大 65535，
    // 直接设 1000000 会设不上，编码器就按自己的默认间隔频繁出关键帧）
    let clamped = clamp_to_range(&pspec, value);
    if let Some(c) = &clamped {
        diag::log!("capture: encoder property {name}={value} out of range, using {c}");
    }
    let value = clamped.as_deref().unwrap_or(value);
    let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match <gst::glib::Value as gst::prelude::GstValueExt>::deserialize(value, pspec.value_type()) {
            Ok(v) => {
                encoder.set_property_from_value(name, &v);
                true
            }
            Err(_) => false,
        }
    }));
    let ok = matches!(applied, Ok(true));
    if !ok {
        diag::log!("capture: failed to set encoder property {name}={value}");
    }
    ok
}

/// 整数属性的取值范围（最小、最大）；不是整数属性时为 None。
pub(crate) fn int_range(pspec: &gst::glib::ParamSpec) -> Option<(i128, i128)> {
    use gst::glib::{ParamSpecInt, ParamSpecInt64, ParamSpecUInt, ParamSpecUInt64};
    if let Some(p) = pspec.downcast_ref::<ParamSpecInt>() {
        Some((p.minimum().into(), p.maximum().into()))
    } else if let Some(p) = pspec.downcast_ref::<ParamSpecUInt>() {
        Some((p.minimum().into(), p.maximum().into()))
    } else if let Some(p) = pspec.downcast_ref::<ParamSpecInt64>() {
        Some((p.minimum().into(), p.maximum().into()))
    } else {
        pspec.downcast_ref::<ParamSpecUInt64>().map(|p| (p.minimum().into(), p.maximum().into()))
    }
}

/// 整数值超出属性范围时返回夹到边上的值；没超出、不是整数时返回 None。
fn clamp_to_range(pspec: &gst::glib::ParamSpec, value: &str) -> Option<String> {
    let (min, max) = int_range(pspec)?;
    let v: i128 = value.trim().parse().ok()?;
    (v < min || v > max).then(|| v.clamp(min, max).to_string())
}

/// NVIDIA 编码器的低延迟设置。
fn configure_nvidia(encoder: &gst::Element, bitrate_kbps: u32, max_qp: i32, gop_size: i32, fps: u8) {
    for (name, value) in [
        // 最快的预设加超低延迟调校：不排队、不回看，每进一帧就出一帧
        ("preset", "p1"),
        ("tune", "ultra-low-latency"),
        ("rc-mode", "cbr"),
        // 这个版本的 NVENC 插件叫 bframes（HEVC 默认就是 0）
        ("bframes", "0"),
        ("rc-lookahead", "0"),
        ("zerolatency", "true"),
        ("repeat-sequence-header", "true"),
    ] {
        set_encoder_option(encoder, name, value);
    }
    configure_nvidia_rate(encoder, bitrate_kbps, max_qp, gop_size, fps);
}

/// 码率相关的设置，运行中换档位时也会重设。
fn configure_nvidia_rate(encoder: &gst::Element, bitrate_kbps: u32, max_qp: i32, gop_size: i32, fps: u8) {
    configure_nvidia_bitrate(encoder, bitrate_kbps, fps);
    for (name, value) in [
        ("gop-size", gop_size.to_string()),
        ("qp-max-i", max_qp.to_string()),
        ("qp-max-p", max_qp.to_string()),
    ] {
        set_encoder_option(encoder, name, &value);
    }
}

/// 只改码率（自动调码率时用）。
fn configure_nvidia_bitrate(encoder: &gst::Element, bitrate_kbps: u32, fps: u8) {
    // 缓冲只留一帧的量：编码器就不会为了画质把某一帧编得特别大（否则画面变化大时超码率，表现为"慢动作"）
    let vbv_kbits = (bitrate_kbps / u32::from(fps.max(1))).max(1);
    for (name, value) in [
        ("bitrate", bitrate_kbps.to_string()),
        ("max-bitrate", bitrate_kbps.to_string()),
        ("vbv-buffer-size", vbv_kbits.to_string()),
    ] {
        set_encoder_option(encoder, name, &value);
    }
}

/// 缩小画面时第一步缩到多大（RGB，不改宽高比）。
///
/// `d3d11convert` 每个输出像素只做一次双线性取样，也就是只看源画面里 2×2 个像素：
/// - 缩小超过 2 倍时，中间的像素直接被跳过，细字会断、会闪（4K 缩到 720p 基本看不清）；
/// - 转 NV12 时色度又是半分辨率，4K 缩 1080p 时每个色度点对应源画面 4×4 个像素却只取了中间 2×2，
///   ClearType 字边上的彩色像素被原样挑出来，字就带彩边。
///
/// 所以先在 RGB 里缩：正好 2 倍时一次取样恰好是 2×2 平均；最后再按原尺寸转 NV12，
/// 色度也就恰好是 2×2 平均。缩小不到 2 倍的直接一步缩到目标大小。
fn first_scale_step(src: Option<(u32, u32)>, tw: u32, th: u32) -> (u32, u32) {
    let Some((sw, sh)) = src.filter(|&(w, h)| w > 0 && h > 0) else {
        return (tw, th);
    };
    // 画面按比例放进目标尺寸后的缩小倍数
    let ratio = (f64::from(sw) / f64::from(tw)).max(f64::from(sh) / f64::from(th));
    if ratio >= 2.0 {
        // 偶数尺寸（NV12 要求），宽高比几乎不变
        ((sw / 2) & !1, (sh / 2) & !1)
    } else {
        (tw, th)
    }
}

#[cfg(test)]
mod scale_tests {
    use super::first_scale_step;

    #[test]
    fn halves_first_only_when_shrinking_by_two_or_more() {
        assert_eq!(first_scale_step(Some((3840, 2160)), 1920, 1080), (1920, 1080));
        assert_eq!(first_scale_step(Some((3840, 2160)), 1280, 720), (1920, 1080));
        assert_eq!(first_scale_step(Some((2560, 1440)), 1280, 720), (1280, 720));
        assert_eq!(first_scale_step(Some((2560, 1440)), 1920, 1080), (1920, 1080));
        assert_eq!(first_scale_step(Some((1920, 1080)), 1920, 1080), (1920, 1080));
        // 16:10 的 4K 屏缩到 720p：第一步保持 16:10
        assert_eq!(first_scale_step(Some((3840, 2400)), 1280, 720), (1920, 1200));
        assert_eq!(first_scale_step(None, 1280, 720), (1280, 720));
    }
}

fn scale_caps(w: u32, h: u32, fps: Option<u8>) -> Result<gst::Caps> {
    let s = match fps {
        Some(fps) => format!(
            "video/x-raw(memory:D3D11Memory),width={w},height={h},framerate={fps}/1,pixel-aspect-ratio=1/1"
        ),
        None => format!("video/x-raw(memory:D3D11Memory),format=BGRA,width={w},height={h},pixel-aspect-ratio=1/1"),
    };
    s.parse::<gst::Caps>().map_err(|_| anyhow::anyhow!("解析 caps 失败: {s}"))
}

/// 采集的显示器的物理像素大小（`-1` 是主屏）。
fn source_size(monitor_index: i32) -> Option<(u32, u32)> {
    let mons = crate::enumerate_monitors();
    let m = if monitor_index < 0 {
        mons.iter().find(|m| m.is_primary)
    } else {
        mons.get(monitor_index as usize)
    }?;
    Some((m.width, m.height))
}

pub struct WinCapturePipeline {
    pipeline: gst::Pipeline,
    /// 第一步缩小（见 [`first_scale_step`]）的尺寸限定，和源画面大小，换档位时一起改
    stage1_filter: gst::Element,
    stage2_filter: gst::Element,
    source_size: Option<(u32, u32)>,
    /// 桌面采集元素（测试源时没有），用于运行中切换是否画光标
    capture: Option<gst::Element>,
    encoder: gst::Element,
    vendor: EncoderVendor,
    encoder_id: String,
    max_mbs_per_second: Option<u32>,
    codec: Codec,
    format_filter: gst::Element,
    current_bitrate_kbps: Arc<AtomicU32>,
    /// 当前帧率（NVIDIA 的码率缓冲按一帧的量算）
    fps: AtomicU32,
    stop: Arc<AtomicBool>,
    /// 发送积压时让新画面等在编码器前面
    gate: Arc<FrameGate>,
    captured: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

/// 两个关键帧之间的帧数。`interval_secs` 为 0 表示不定时发关键帧，只在控制端请求时才发。
///
/// 关键帧比普通帧大几十倍（4K 约 2 MB），每发一个就是一次流量尖峰。远程桌面不需要随机拖动进度，
/// 丢包后控制端会主动请求，所以默认不定时发。
fn gop_size_for(fps: u8, interval_secs: u32) -> i32 {
    if interval_secs == 0 {
        // 60 帧/秒下约 4.6 小时
        1_000_000
    } else {
        i32::from(fps) * interval_secs as i32
    }
}

/// Limit only adapters that publish a specific H.264 level. A macroblock covers
/// 16 × 16 pixels, including the padding at the lower edge of a 1080p picture.
fn encoder_fps(profile: VideoProfile, max_mbs_per_second: Option<u32>) -> Result<u8> {
    let Some(limit) = max_mbs_per_second.filter(|_| profile.codec == Codec::H264) else {
        return Ok(profile.fps);
    };
    let width = u32::from(profile.width().context("不支持的分辨率")?);
    let mbs = width.div_ceil(16) * u32::from(profile.height).div_ceil(16);
    let max = limit / mbs;
    stream_proto::profile::SUPPORTED_FPS.iter().copied()
        .filter(|&fps| fps <= profile.fps && u32::from(fps) <= max)
        .max().context("当前 H.264 编码器不支持这个分辨率，请降低分辨率或切换编码器")
}

impl WinCapturePipeline {
    pub fn start(config: &CaptureConfig, tx: mpsc::Sender<PipelineEvent>) -> Result<Self> {
        Self::start_with_probe(config, tx, None)
    }

    /// 仅静态诊断允许指定未在界面列出的同卡编码接口，且必须使用测试源。
    pub(crate) fn start_with_probe(
        config: &CaptureConfig,
        tx: mpsc::Sender<PipelineEvent>,
        static_probe: Option<&EncoderChoice>,
    ) -> Result<Self> {
        if static_probe.is_some() && config.source != CaptureSource::Test {
            bail!("静止图诊断只允许使用测试源");
        }
        if !config.profile.is_valid() {
            bail!("不支持的档位: {:?}", config.profile);
        }
        let width = config
            .profile
            .width()
            .context("无法解析视频宽度")?;
        let height = config.profile.height;
        let source_desc = match config.source {
            CaptureSource::Desktop => {
                let api = match config.capture_api {
                    CaptureApi::Auto | CaptureApi::Wgc => "wgc",
                    CaptureApi::Dxgi => "dxgi",
                };
                let mode = match config.capture_mode {
                    CaptureMode::Event => "event",
                    CaptureMode::Tick => "tick",
                };
                let border = if api == "wgc" { " show-border=false" } else { "" };
                diag::log!(
                    "capture: api={api} monitor={} show-cursor={}",
                    config.monitor_index, config.cursor_embedded,
                );
                // 指定显示器时传 HMONITOR（插件的 monitor-index 按 DXGI 顺序计数，和我们的序号对不上）
                let target = if config.monitor_index < 0 {
                    "monitor-index=-1".to_string()
                } else {
                    let handle = monitor_handle(config.monitor_index)
                        .with_context(|| format!("显示器序号 {} 不存在", config.monitor_index))?;
                    format!("monitor-handle={handle}")
                };
                format!(
                    "lanscreencapsrc name=capture capture-mode={mode} capture-api={api}{border} \
                     show-cursor={show_cursor} {target} ! video/x-raw(memory:D3D11Memory)",
                    show_cursor = config.cursor_embedded
                )
            }
            CaptureSource::Test => {
                // smpte75 是纯色条，普通 smpte 图案含有一直变化的噪声块。
                let pattern = if static_probe.is_some() { "smpte75" } else { "ball" };
                format!(
                    "videotestsrc is-live=true pattern={pattern} ! video/x-raw,width=1920,height=1080 ! d3d11upload"
                )
            }
        };

        let codec = config.profile.codec;
        let choice = match (static_probe, &config.encoder_id) {
            (Some(probe), _) => probe.clone(),
            (_, Some(id)) => EncoderChoice::by_id(id).with_context(|| format!("这台机器上没有编码器 {id}"))?,
            (_, None) => EncoderChoice::auto().context("这台机器上没有可用的硬件编码器")?,
        };
        if !choice.codecs.contains(&codec) {
            bail!("编码器 {} 不支持 {codec}", choice.label());
        }
        let vendor = choice.vendor;
        let enc_element = choice.element(codec).with_context(|| format!("Windows 主机不支持 {codec} 编码"))?;
        let max_mbs_per_second = if vendor == EncoderVendor::Amf && codec == Codec::H264 {
            gst::ElementFactory::find(&enc_element).and_then(|f| {
                f.metadata("ggyc-h264-max-macroblocks-per-second")?.parse().ok()
            })
        } else {
            None
        };
        let fps = encoder_fps(config.profile, max_mbs_per_second)?;
        let effective = VideoProfile { fps, ..config.profile };
        let bitrate_kbps = effective.target_bitrate_kbps(config.bitrate_override_kbps);
        let max_qp = effective.max_qp(config.max_qp_override);
        let gop_size = gop_size_for(fps, config.keyframe_interval_secs);
        let (media, parser) = match codec {
            Codec::H264 => ("video/x-h264", "h264parse"),
            _ => ("video/x-h265", "h265parse"),
        };
        // 两种编码都不用 B 帧（AMF 的 HEVC 编码器本来就没有），保证每进一帧就出一帧。
        // 流畅模式下 AMF 用“低延迟”而不是“超低延迟”：同样不排队，画质更稳
        let smooth = config.latency_mode == stream_proto::LatencyMode::Smooth;
        let amf_usage = if smooth { "low-latency" } else { "ultra-low-latency" };
        let encode_desc = match (vendor, codec) {
            // 除 AMF 外，属性都在管线建好之后逐个设（见 configure_nvidia / configure_qsv / configure_mf）
            (_, Codec::H264) if vendor != EncoderVendor::Amf => format!(
                "{enc_element} name=encoder ! {media},stream-format=byte-stream,alignment=au ! \
                 {parser} name=parse config-interval=-1"
            ),
            (EncoderVendor::Nvidia | EncoderVendor::Qsv | EncoderVendor::MediaFoundation, _) => format!(
                "{enc_element} name=encoder ! {media},profile=main,stream-format=byte-stream,alignment=au ! \
                 {parser} name=parse config-interval=-1"
            ),
            (EncoderVendor::Amf, Codec::H264) => format!(
                "{enc_element} name=encoder usage={amf_usage} b-frames=0 gop-size={gop_size} bitrate={bitrate_kbps} max-qp={max_qp} ! \
                 video/x-h264,profile=constrained-baseline,stream-format=byte-stream,alignment=au ! \
                 h264parse name=parse config-interval=-1"
            ),
            // profile=main 同时把输入限定为 8 位 NV12（编码器也接受 10 位 P010）
            (EncoderVendor::Amf, _) => format!(
                "{enc_element} name=encoder usage={amf_usage} gop-size={gop_size} bitrate={bitrate_kbps} max-qp-i={max_qp} max-qp-p={max_qp} ! \
                 video/x-h265,profile=main,stream-format=byte-stream,alignment=au ! \
                 h265parse name=parse config-interval=-1"
            ),
        };
        // 缩小分两步在 RGB 里做，最后按原尺寸转 NV12（原因见 first_scale_step）。
        // 尺寸没变的那一步 d3d11convert 直接放行，不多拷贝
        let src_size = match config.source {
            CaptureSource::Desktop => source_size(config.monitor_index),
            CaptureSource::Test => Some((1920, 1080)),
        };
        let (w1, h1) = first_scale_step(src_size, u32::from(width), u32::from(height));
        diag::log!(
            "capture: scaling source={src_size:?} step1={w1}x{h1} target={width}x{height}"
        );
        let pipeline_str = format!(
            "{source_desc} ! d3d11convert name=convert ! \
             capsfilter name=stage1 caps=\"video/x-raw(memory:D3D11Memory),format=BGRA,width={w1},height={h1},pixel-aspect-ratio=1/1\" ! \
             d3d11convert name=convert2 ! \
             capsfilter name=stage2 caps=\"video/x-raw(memory:D3D11Memory),format=BGRA,width={width},height={height},pixel-aspect-ratio=1/1\" ! \
             d3d11convert name=convert3 ! \
             capsfilter name=format caps=\"video/x-raw(memory:D3D11Memory),width={width},height={height},framerate={fps}/1,pixel-aspect-ratio=1/1\" ! \
             {encode_desc} ! \
             appsink name=sink sync=false async=false max-buffers=2 drop=false emit-signals=false"
        );

        let element = gst::parse::launch(&pipeline_str)
            .with_context(|| format!("创建 GStreamer 采集编码管线失败: {pipeline_str}"))?;
        let pipeline = element
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("launch 结果不是 GstPipeline"))?;

        let convert = pipeline
            .by_name("convert")
            .context("找不到 convert 元素")?;
        let encoder = pipeline
            .by_name("encoder")
            .context("找不到 encoder 元素")?;
        configure_encoder(vendor, &encoder, bitrate_kbps, max_qp, gop_size, fps, smooth);
        diag::log!(
            "capture: encoder {} ({enc_element}) codec={codec} bitrate_kbps={bitrate_kbps}",
            choice.label()
        );
        let format_filter = pipeline
            .by_name("format")
            .context("找不到 format capsfilter")?;
        let sink = pipeline
            .by_name("sink")
            .context("找不到 appsink")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("sink 不是 AppSink"))?;

        // 用 pts 关联采集时间与编码完成时间
        let pending_raw: Arc<Mutex<HashMap<u64, (Instant, u32)>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let encoded_timings: Arc<Mutex<HashMap<u64, (u32, u32)>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let gate = Arc::new(FrameGate::default());
        let captured = Arc::new(AtomicBool::new(false));
        if let Some(convert_sink_pad) = convert.static_pad("sink") {
            let pending_clone = pending_raw.clone();
            let conv_weak = convert.downgrade();
            let gate = gate.clone();
            let captured = captured.clone();
            convert_sink_pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                captured.store(true, Ordering::Relaxed);
                // 先等再计时：等的时间算进采集耗时，端到端延迟才是真的。采集插件在这期间会留着最新的画面
                gate.pass();
                if let Some(buf) = info.buffer()
                    && let Some(pts) = buf.pts()
                    && let Some(seg_ev) = pad.sticky_event::<gst::event::Segment>(0)
                    && let gst::GenericFormattedValue::Time(Some(running)) =
                        seg_ev.segment().to_running_time(pts)
                {
                    let mut capture_us = 0u32;
                    if let Some(conv) = conv_weak.upgrade()
                        && let Some(clock) = conv.clock()
                        && let Some(base) = conv.base_time()
                    {
                        let pipeline_now = clock.time().saturating_sub(base);
                        let elapsed = pipeline_now.saturating_sub(running);
                        capture_us = (elapsed.nseconds() / 1000) as u32;
                    }
                    let mut map = pending_clone.lock().unwrap();
                    if map.len() > 240 {
                        map.clear();
                    }
                    map.insert(running.nseconds(), (Instant::now(), capture_us));
                }
                gst::PadProbeReturn::Ok
            });
        }

        if let Some(enc_src_pad) = encoder.static_pad("src") {
            let pending_clone = pending_raw.clone();
            let timings_clone = encoded_timings.clone();
            enc_src_pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                if let Some(buf) = info.buffer()
                    && let Some(pts) = buf.pts()
                    && let Some(seg_ev) = pad.sticky_event::<gst::event::Segment>(0)
                    && let gst::GenericFormattedValue::Time(Some(running)) =
                        seg_ev.segment().to_running_time(pts)
                {
                    let key = running.nseconds();
                    if let Some((start_at, cap_us)) = take_pending(&mut pending_clone.lock().unwrap(), key) {
                        let enc_us = start_at.elapsed().as_micros() as u32;
                        let mut tmap = timings_clone.lock().unwrap();
                        if tmap.len() > 240 {
                            tmap.clear();
                        }
                        tmap.insert(key, (cap_us, enc_us));
                    }
                }
                gst::PadProbeReturn::Ok
            });
        }

        let change = pipeline.set_state(gst::State::Playing);
        if let Err(err) = change {
            let bus_err = drain_bus_error(&pipeline);
            let _ = pipeline.set_state(gst::State::Null);
            bail!(
                "启动采集管线失败: {err:?}{}",
                bus_err
                    .map(|(src, msg)| format!(" ({src}: {msg})"))
                    .unwrap_or_default()
            );
        }

        // 启动后强制出关键帧
        send_force_keyframe(&encoder);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = stop.clone();
        let pipe_clone = pipeline.clone();
        let worker = std::thread::Builder::new()
            .name("ggyc-win-capture".into())
            .spawn(move || {
                let bus = pipe_clone.bus();
                let mut pulled = 0u64;
                while !stop_clone.load(Ordering::Relaxed) {
                    if let Some(ref b) = bus {
                        while let Some(msg) = b.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]) {
                            match msg.view() {
                                gst::MessageView::Error(e) => {
                                    let src = e
                                        .src()
                                        .map(|s| s.name().to_string())
                                        .unwrap_or_else(|| "capture".into());
                                    send_event(&tx, &stop_clone, PipelineEvent::Error {
                                        source: src,
                                        message: error_text(e),
                                    });
                                    return;
                                }
                                gst::MessageView::Eos(_) => {
                                    send_event(&tx, &stop_clone, PipelineEvent::Eos);
                                    return;
                                }
                                _ => {}
                            }
                        }
                    }

                    let sample = sink.try_pull_sample(gst::ClockTime::from_mseconds(25));
                    let Some(sample) = sample else {
                        if sink.is_eos() {
                            if stop_clone.load(Ordering::Relaxed) {
                                // 是我们自己在停管线
                                return;
                            }
                            // appsink 没起来或被停掉时 is_eos 也是真（比如编码器在启动阶段失败、管线退回 READY），
                            // 这时真正的原因在总线的错误消息里，可能比这里晚到一点，等一下再取
                            let (_, state, pending) = pipe_clone.state(gst::ClockTime::ZERO);
                            if let Some((source, message)) = drain_bus_error(&pipe_clone) {
                                send_event(&tx, &stop_clone, PipelineEvent::Error { source, message });
                            } else {
                                diag::warn!(
                                    "capture: appsink reports EOS without an error (pipeline state={state:?} pending={pending:?}, pulled={pulled})"
                                );
                                send_event(&tx, &stop_clone, PipelineEvent::Eos);
                            }
                            return;
                        }
                        continue;
                    };

                    pulled += 1;
                    if pulled == 1 && diag::enabled() && let Some(enc) = pipe_clone.by_name("encoder") {
                        // 插件开始出帧后读回设置。这是插件配置，不能当成驱动每一帧用的实际 QP。
                        for &name in min_qp_names(vendor, &enc) {
                            let value = read_qp(&enc, name).unwrap_or_else(|| "-".into());
                            diag::log!("capture: encoder property {name}={value} requested={}", min_qp(max_qp));
                        }
                    }
                    let Some(buf) = sample.buffer() else {
                        continue;
                    };
                    let is_keyframe = !buf.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    let pts_ns = buf.pts().map(|p| p.nseconds()).unwrap_or(0);
                    let running_ns = buf
                        .pts()
                        .and_then(|pts| match sample.segment()?.to_running_time(pts) {
                            gst::GenericFormattedValue::Time(Some(rt)) => Some(rt.nseconds()),
                            _ => None,
                        })
                        .unwrap_or(pts_ns);
                    let (capture_us, encode_us) = encoded_timings
                        .lock()
                        .unwrap()
                        .remove(&running_ns)
                        .unwrap_or((0, 0));

                    let Ok(map) = buf.map_readable() else {
                        continue;
                    };
                    let data = Bytes::copy_from_slice(map.as_slice());
                    drop(map);

                    let frame = EncodedFrame {
                        data,
                        is_keyframe,
                        capture_us,
                        encode_us,
                    };
                    if !send_event(&tx, &stop_clone, PipelineEvent::Frame(frame)) {
                        return;
                    }
                }
            })
            .context("创建采集拉取线程失败")?;

        Ok(Self {
            capture: pipeline.by_name("capture"),
            stage1_filter: pipeline.by_name("stage1").context("找不到 stage1 capsfilter")?,
            stage2_filter: pipeline.by_name("stage2").context("找不到 stage2 capsfilter")?,
            source_size: src_size,
            pipeline,
            encoder,
            vendor,
            encoder_id: choice.id(),
            max_mbs_per_second,
            codec,
            format_filter,
            current_bitrate_kbps: Arc::new(AtomicU32::new(bitrate_kbps)),
            fps: AtomicU32::new(u32::from(fps)),
            stop,
            gate,
            captured,
            worker: Some(worker),
        })
    }
}

impl VideoPipeline for WinCapturePipeline {
    fn update_profile(
        &self,
        profile: VideoProfile,
        bitrate_override_kbps: Option<u32>,
        max_qp_override: Option<i32>,
        keyframe_interval_secs: u32,
    ) -> Result<()> {
        let width = profile.width().context("不支持的分辨率")?;
        let height = profile.height;
        let fps = encoder_fps(profile, self.max_mbs_per_second)?;
        if fps != profile.fps {
            bail!("目标档位超过编码器级别，需要按 {fps} fps 重建管线");
        }
        let bitrate = profile.target_bitrate_kbps(bitrate_override_kbps);
        let max_qp = profile.max_qp(max_qp_override);
        let gop_size = gop_size_for(fps, keyframe_interval_secs);

        if profile.codec != self.codec {
            bail!("换编码格式需要重建管线");
        }
        // 各个编码器的属性名和类型都不一样
        match (self.vendor, self.codec) {
            (EncoderVendor::Nvidia, _) => configure_nvidia_rate(&self.encoder, bitrate, max_qp, gop_size, fps),
            (EncoderVendor::MediaFoundation, _) => configure_mf_rate(&self.encoder, bitrate, max_qp, gop_size, fps),
            (EncoderVendor::Qsv, _) => configure_qsv_rate(&self.encoder, bitrate, max_qp, gop_size),
            (EncoderVendor::Amf, Codec::Hevc) => {
                self.encoder.set_property("bitrate", bitrate);
                self.encoder.set_property("max-qp-i", max_qp);
                self.encoder.set_property("max-qp-p", max_qp);
                self.encoder.set_property("gop-size", gop_size as u32);
            }
            (EncoderVendor::Amf, _) => {
                self.encoder.set_property("bitrate", bitrate);
                self.encoder.set_property("max-qp", max_qp);
                self.encoder.set_property("gop-size", gop_size);
            }
        }
        configure_min_qp(self.vendor, &self.encoder, max_qp);
        self.current_bitrate_kbps.store(bitrate, Ordering::Relaxed);
        self.fps.store(u32::from(fps), Ordering::Relaxed);

        let (tw, th) = (u32::from(width), u32::from(height));
        let (w1, h1) = first_scale_step(self.source_size, tw, th);
        // 从前往后改，每一步收到的都是新尺寸
        self.stage1_filter.set_property("caps", scale_caps(w1, h1, None)?);
        self.stage2_filter.set_property("caps", scale_caps(tw, th, None)?);
        self.format_filter.set_property("caps", scale_caps(tw, th, Some(fps))?);
        send_force_keyframe(&self.encoder);
        Ok(())
    }

    fn force_keyframe(&self) -> Result<()> {
        send_force_keyframe(&self.encoder);
        Ok(())
    }

    fn set_bitrate_kbps(&self, kbps: u32) -> Result<()> {
        match self.vendor {
            EncoderVendor::Nvidia => {
                let fps = self.fps.load(Ordering::Relaxed).clamp(1, 255) as u8;
                configure_nvidia_bitrate(&self.encoder, kbps, fps);
            }
            EncoderVendor::MediaFoundation => {
                let fps = self.fps.load(Ordering::Relaxed).clamp(1, 255) as u8;
                configure_mf_bitrate(&self.encoder, kbps, fps);
            }
            EncoderVendor::Qsv => configure_qsv_bitrate(&self.encoder, kbps),
            EncoderVendor::Amf => self.encoder.set_property("bitrate", kbps),
        }
        self.current_bitrate_kbps.store(kbps, Ordering::Relaxed);
        Ok(())
    }

    fn effective_fps(&self) -> Option<u8> {
        Some(self.fps.load(Ordering::Relaxed) as u8)
    }

    fn encoder_id(&self) -> Option<String> {
        Some(self.encoder_id.clone())
    }

    fn captured(&self) -> bool {
        self.captured.load(Ordering::Relaxed)
    }

    fn frame_gate(&self) -> Option<Arc<FrameGate>> {
        Some(self.gate.clone())
    }

    fn set_cursor_embedded(&self, embedded: bool) -> Result<()> {
        // 采集插件每帧读取这个属性，运行中修改立即生效
        if let Some(capture) = &self.capture {
            capture.set_property("show-cursor", embedded);
        }
        Ok(())
    }

    fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps.load(Ordering::Relaxed)
    }
}

impl Drop for WinCapturePipeline {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // 停管线要等采集线程返回，先放走等在闸门前的画面
        self.gate.close();
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// 编码器输出的时间戳和输入对得上的允许误差。Intel QSV 内部按 90 kHz（约 11 µs 一格）记时间戳，
/// 转回来有舍入，精确匹配只有第一帧对得上，编码耗时就一直显示 0（2026-12-09 在 Iris Xe 上实测）。
const PTS_MATCH_TOLERANCE_NS: u64 = 100_000;

/// 按输出帧的时间取出对应的输入记录：先精确匹配，对不上再找误差以内最近的那个。
fn take_pending<V>(map: &mut HashMap<u64, V>, key: u64) -> Option<V> {
    if let Some(v) = map.remove(&key) {
        return Some(v);
    }
    let nearest = map
        .keys()
        .copied()
        .filter(|k| k.abs_diff(key) <= PTS_MATCH_TOLERANCE_NS)
        .min_by_key(|k| k.abs_diff(key))?;
    map.remove(&nearest)
}

#[cfg(test)]
mod pts_match_tests {
    use super::*;

    #[test]
    fn matches_exact_then_within_tolerance() {
        let mut map: HashMap<u64, u32> = HashMap::new();
        map.insert(11_111_111, 1);
        map.insert(22_222_222, 2);
        // 90 kHz 舍入后差几微秒
        assert_eq!(take_pending(&mut map, 11_111_100), Some(1));
        assert_eq!(take_pending(&mut map, 22_222_222), Some(2));
        map.insert(33_333_333, 3);
        assert_eq!(take_pending(&mut map, 33_833_333), None);
    }
}

fn send_force_keyframe(encoder: &gst::Element) {
    if let Some(pad) = encoder.static_pad("src") {
        let ev = gst_video::UpstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        pad.send_event(ev);
    }
}

fn drain_bus_error(pipeline: &gst::Pipeline) -> Option<(String, String)> {
    let bus = pipeline.bus()?;
    while let Some(msg) = bus.timed_pop_filtered(
        gst::ClockTime::from_mseconds(200),
        &[gst::MessageType::Error],
    ) {
        if let gst::MessageView::Error(e) = msg.view() {
            let src = e
                .src()
                .map(|s| s.name().to_string())
                .unwrap_or_else(|| "pipeline".into());
            return Some((src, error_text(e)));
        }
    }
    None
}

/// 错误消息加上 GStreamer 的调试信息（哪个文件哪一行、驱动返回了什么），光看错误本身常常看不出原因。
fn error_text(e: &gst::message::Error) -> String {
    match e.debug() {
        Some(debug) => format!("{} ({debug})", e.error()),
        None => e.error().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{WinVideoDecoder, init_gstreamer};
    use stream_client::VideoSink;
    use stream_proto::{CompletedFrame, Quality};

    #[test]
    fn minimum_qp_respects_the_explicit_quality_limit() {
        assert_eq!(min_qp(51), 20);
        assert_eq!(min_qp(18), 18);
        assert_eq!(min_qp(0), 0);
    }

    #[test]
    fn static_probe_rejects_desktop_before_initializing_the_pipeline() {
        let (tx, _rx) = mpsc::channel(1);
        let probe = EncoderChoice { vendor: EncoderVendor::Nvidia, device: 0, hevc_device: None, adapter: String::new(), codecs: vec![] };
        let result = WinCapturePipeline::start_with_probe(&CaptureConfig::default(), tx, Some(&probe));
        assert!(result.is_err_and(|e| e.to_string().contains("只允许使用测试源")));
    }

    #[test]
    fn amf_level_only_limits_unrepresentable_h264_profiles() {
        let mut p = VideoProfile { height: 2160, fps: 144, ..Default::default() };
        assert_eq!(encoder_fps(p, Some(2_073_600)).unwrap(), 60);
        assert_eq!(encoder_fps(p, Some(8_355_840)).unwrap(), 144);
        assert_eq!(encoder_fps(p, None).unwrap(), 144);
        assert!(encoder_fps(p, Some(522_240)).is_err());
        p.codec = Codec::Hevc;
        assert_eq!(encoder_fps(p, Some(522_240)).unwrap(), 144);
        p.codec = Codec::H264;
        p.height = 1080;
        assert_eq!(encoder_fps(p, Some(2_073_600)).unwrap(), 144);
        assert_eq!(encoder_fps(p, Some(522_240)).unwrap(), 60);
    }

    /// 插件只在有 AMD 硬件编码器时注册 AMF 元素；没有时这些测试跳过。
    fn has_amf(element: &str) -> bool {
        init_gstreamer(&crate::test_plugin_dir()).unwrap();
        let found = gst::ElementFactory::find(element).is_some();
        if !found {
            eprintln!("跳过：这台机器没有 {element}");
        }
        found
    }

    /// 按名字设编码器属性：有的设上，没有的、值不对的跳过，都不能崩。
    #[test]
    fn encoder_options_are_set_when_present_and_skipped_otherwise() {
        if !has_amf("amfh265enc") {
            return;
        }
        let encoder = gst::ElementFactory::make("amfh265enc").build().unwrap();
        set_encoder_option(&encoder, "bitrate", "4321");
        assert_eq!(encoder.property::<u32>("bitrate"), 4321);
        set_encoder_option(&encoder, "usage", "ultra-low-latency");
        set_encoder_option(&encoder, "no-such-property", "1");
        set_encoder_option(&encoder, "bitrate", "not-a-number");
        set_encoder_option(&encoder, "usage", "no-such-preset");
        assert_eq!(encoder.property::<u32>("bitrate"), 4321);
        configure_min_qp(EncoderVendor::Amf, &encoder, 51);
        assert_eq!(read_qp(&encoder, "min-qp-i").as_deref(), Some("20"));
        assert_eq!(read_qp(&encoder, "min-qp-p").as_deref(), Some("20"));
        configure_min_qp(EncoderVendor::Amf, &encoder, 18);
        assert_eq!(read_qp(&encoder, "min-qp-i").as_deref(), Some("18"));
        assert_eq!(read_qp(&encoder, "min-qp-p").as_deref(), Some("18"));
        let h264 = gst::ElementFactory::make("amfh264enc").build().unwrap();
        configure_min_qp(EncoderVendor::Amf, &h264, 51);
        assert_eq!(read_qp(&h264, "min-qp").as_deref(), Some("20"));
    }

    #[tokio::test]
    async fn videotestsrc_amf_h264_encode_and_d3d11_decode_and_switch() {
        if !has_amf("amfh264enc") {
            return;
        }
        encode_decode_and_switch(Codec::H264).await;
    }

    #[tokio::test]
    async fn videotestsrc_amf_hevc_encode_and_d3d11_decode_and_switch() {
        if !has_amf("amfh265enc") {
            return;
        }
        assert!(WinPipelineFactory.supported_codecs().contains(&Codec::Hevc));
        encode_decode_and_switch(Codec::Hevc).await;
    }

    async fn encode_decode_and_switch(codec: Codec) {
        init_gstreamer(&crate::test_plugin_dir()).unwrap();
        let factory = WinPipelineFactory;
        let cfg = CaptureConfig {
            source: CaptureSource::Test,
            profile: VideoProfile { codec, ..Default::default() },
            keyframe_interval_secs: 1,
            ..Default::default()
        };
        let (tx, mut rx) = mpsc::channel(32);
        let pipe = factory.create(&cfg, tx).unwrap();
        let mut decoder = WinVideoDecoder::new().unwrap();

        let mut encoded_total = 0usize;
        let mut decoded_total = 0usize;
        let mut saw_nonzero_encode = false;
        let mut switched = false;
        let deadline = Instant::now() + Duration::from_secs(10);

        while decoded_total < 20 && Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
                Ok(Some(PipelineEvent::Frame(f))) => {
                    encoded_total += 1;
                    if f.encode_us > 0 {
                        saw_nonzero_encode = true;
                    }
                    decoder
                        .push_encoded(&CompletedFrame {
                            frame_id: encoded_total as u32,
                            capture_ts_us: 0,
                            codec,
                            is_keyframe: f.is_keyframe,
                            payload: f.data,
                        })
                        .unwrap();
                    if !switched && encoded_total == 8 {
                        switched = true;
                        pipe.update_profile(
                            VideoProfile {
                                height: 720,
                                fps: 60,
                                quality: Quality::High,
                                codec,
                            },
                            None,
                            None,
                            1,
                        )
                        .unwrap();
                    }
                }
                Ok(Some(PipelineEvent::Error { source, message })) => {
                    panic!("pipeline error from {source}: {message}");
                }
                Ok(Some(PipelineEvent::Eos)) => {
                    panic!("unexpected EOS after {encoded_total} frames");
                }
                Ok(None) | Err(_) => {}
            }
            decoded_total += decoder.drain_decode_samples().len();
        }
        decoder.finish().unwrap();
        decoded_total += decoder.drain_decode_samples().len();
        drop(pipe);

        assert!(switched, "never switched: encoded={encoded_total} decoded={decoded_total}");
        assert!(saw_nonzero_encode, "encode_us remained zero for all frames");
        assert!(decoded_total >= 15, "only decoded {decoded_total} (encoded {encoded_total})");
    }
}

#[test]
fn fallback_is_codec_specific_and_failure_clears_it() {
    let monitor = u64::MAX;
    let key = (monitor, Codec::H264);
    let table = fallback_table();
    table.lock().unwrap().insert(key, "test-only".into());
    assert!(!table.lock().unwrap().contains_key(&(monitor, Codec::Hevc)));
    WinPipelineFactory.encoder_gave_up("test-only");
    assert!(!table.lock().unwrap().contains_key(&key));
}
