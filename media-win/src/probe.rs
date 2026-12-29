//! 编码器诊断（`ggyc probe-encoders`）：列出这台机器上每个硬件编码器的全部属性和取值范围，
//! 再用真正的采集编码管线把每个编码器各跑几秒，统计帧率、关键帧、编码耗时和码率。
//!
//! 结果都写进诊断日志，方便在没有开发环境的机器上（比如 Intel 核显的笔记本）跑一下把日志发回来。

use std::time::{Duration, Instant};

use gstreamer::{self as gst, glib, prelude::*};
use stream_host::{CaptureConfig, CaptureSource, NalStats, PipelineEvent};
use stream_proto::{Codec, Quality, VideoProfile};
use tokio::sync::mpsc;

use crate::{
    capture::{WinCapturePipeline, configure_encoder, int_range},
    gpus::{EncoderChoice, EncoderVendor, available_decoders, available_encoders, hardware_encoders},
};

/// 把 GStreamer 自己的日志也写进诊断日志：所有类别的警告和错误（主机启动时已经开了，见
/// [`crate::forward_gst_warnings`]），这里再加上编码器、D3D11 设备的信息级日志。
struct ProbeLogs(Vec<(gst::DebugCategory, gst::DebugLevel)>);

impl Drop for ProbeLogs {
    fn drop(&mut self) {
        for (category, level) in self.0.drain(..) { category.set_threshold(level); }
    }
}

fn forward_gst_logs() -> ProbeLogs {
    crate::forward_gst_warnings();
    let mut restore = ProbeLogs(Vec::new());
    for name in ["nvencoder", "nvh264encoder", "nvh265encoder", "d3d11device", "qsvencoder", "amfencoder", "mfvideoencoder"] {
        if let Some(cat) = gst::DebugCategory::get(name) {
            restore.0.push((cat, cat.threshold()));
            cat.set_threshold(gst::DebugLevel::Info);
        }
    }
    restore
}

/// 最小管线检查：测试画面直接送进编码器跑 60 帧，看能不能跑完。返回结果描述。
fn bare_encode(element: &str, d3d11_input: bool, settings: Option<EncoderVendor>) -> String {
    let upload = if d3d11_input { " ! d3d11upload" } else { "" };
    let desc = format!(
        "videotestsrc num-buffers=60 ! video/x-raw,format=NV12,width=1280,height=720,framerate=60/1{upload} ! \
         {element} name=enc ! fakesink sync=false"
    );
    let pipeline = match gst::parse::launch(&desc).map(|e| e.downcast::<gst::Pipeline>()) {
        Ok(Ok(p)) => p,
        Ok(Err(_)) => return "not a pipeline".into(),
        Err(err) => return format!("cannot build: {err}"),
    };
    if let (Some(vendor), Some(enc)) = (settings, pipeline.by_name("enc")) {
        configure_encoder(vendor, &enc, 8000, 51, 1_000_000, 60, false);
    }
    let started = Instant::now();
    if let Err(err) = pipeline.set_state(gst::State::Playing) {
        let _ = pipeline.set_state(gst::State::Null);
        return format!("cannot start: {err:?}");
    }
    let bus = pipeline.bus().expect("管线一定有总线");
    let result = match bus.timed_pop_filtered(gst::ClockTime::from_seconds(15), &[gst::MessageType::Eos, gst::MessageType::Error]) {
        Some(msg) => match msg.view() {
            gst::MessageView::Eos(_) => format!("OK, 60 frames in {:.2} s", started.elapsed().as_secs_f64()),
            gst::MessageView::Error(e) => format!(
                "ERROR from {}: {} ({})",
                e.src().map(|s| s.name().to_string()).unwrap_or_default(),
                e.error(),
                e.debug().map(|d| d.to_string()).unwrap_or_default()
            ),
            _ => "?".into(),
        },
        None => "timed out after 15 s".into(),
    };
    let _ = pipeline.set_state(gst::State::Null);
    result
}

fn bare_checks(e: &EncoderChoice) {
    for codec in &e.codecs {
        let Some(element) = e.element(*codec) else { continue };
        for (what, d3d11, settings) in [
            ("system memory, defaults", false, None),
            ("D3D11 memory, defaults", true, None),
            ("D3D11 memory, our low-latency settings", true, Some(e.vendor)),
        ] {
            if settings == Some(EncoderVendor::Amf) {
                continue;
            }
            diag::log!("probe: BARE {element} [{what}]: {}", bare_encode(&element, d3d11, settings));
        }
    }
}

/// 一个元素的所有可写属性：名字、类型、当前值、取值范围或可选值。
fn dump_properties(element_name: &str) {
    let Ok(element) = gst::ElementFactory::make(element_name).build() else {
        diag::log!("probe: cannot create {element_name}");
        return;
    };
    diag::log!("probe: ---- properties of {element_name} ----");
    for pspec in element.list_properties().iter() {
        if !pspec.flags().contains(glib::ParamFlags::WRITABLE) {
            continue;
        }
        let name = pspec.name();
        if matches!(name, "name" | "parent") {
            continue;
        }
        let value = element.property_value(name);
        let current = value.serialize().map(|s| s.to_string()).unwrap_or_else(|_| "?".into());
        let extra = if let Some((min, max)) = int_range(pspec) {
            format!(" range {min}..={max}")
        } else if let Some(e) = pspec.downcast_ref::<glib::ParamSpecEnum>() {
            let values: Vec<String> =
                e.enum_class().values().iter().map(|v| format!("{}={}", v.value(), v.nick())).collect();
            format!(" values [{}]", values.join(", "))
        } else {
            String::new()
        };
        let changeable = if pspec.flags().bits() & gst::PARAM_FLAG_MUTABLE_PLAYING.bits() != 0 {
            " (changeable while playing)"
        } else {
            ""
        };
        diag::log!(
            "probe:   {name}: {} = {current}{extra}{changeable}",
            pspec.value_type().name()
        );
    }
}

/// 还没出帧就结束或出错时最多试几次（正式会话里管线会自动重建，这里也照样重试）
const MAX_ATTEMPTS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeSource {
    Test,
    Static,
    Desktop,
}

fn report(source: ProbeSource, label: &str, result: std::fmt::Arguments<'_>) {
    diag::log!("probe: RESULT {label}: {result}");
    if source == ProbeSource::Static {
        // 无界面诊断即使写不了日志，也把结果直接留在终端。
        println!("{label}  {result}");
    }
}

/// 用真正的采集编码管线跑一个编码器，打印统计结果。
fn run_encoder(choice: &EncoderChoice, codec: Codec, source: ProbeSource, height: u16, fps: u8, secs: u64) {
    run_encoder_attempt(choice, codec, source, height, fps, secs, 1);
}

fn run_encoder_attempt(choice: &EncoderChoice, codec: Codec, source: ProbeSource, height: u16, fps: u8, secs: u64, attempt: u32) {
    let id = choice.id();
    let label = format!("{id} {codec} {height}p{fps} {source:?}");
    let profile = VideoProfile { height, fps, quality: Quality::Standard, codec };
    let cfg = CaptureConfig {
        source: if source == ProbeSource::Desktop { CaptureSource::Desktop } else { CaptureSource::Test },
        profile,
        encoder_id: Some(id),
        ..CaptureConfig::default()
    };
    let (tx, mut rx) = mpsc::channel(64);
    let static_probe = (source == ProbeSource::Static).then_some(choice);
    let pipe = match WinCapturePipeline::start_with_probe(&cfg, tx, static_probe) {
        Ok(p) => p,
        Err(err) => {
            report(source, &label, format_args!("failed to start: {err:#}"));
            return;
        }
    };
    let started = Instant::now();
    let (mut frames, mut keyframes) = (0u64, 0u64);
    let mut nal_stats = NalStats::default();
    let mut encode_us: Vec<u32> = Vec::new();
    let mut zero_timings = 0u64;
    let mut keyframe_at: Vec<f64> = Vec::new();
    let mut first_frame: Option<f64> = None;
    let mut error = None;
    // 静止图不把启动时的关键帧和随后的画质收敛算进稳态码率。
    let warmup = if source == ProbeSource::Static { Duration::from_secs(1) } else { Duration::ZERO };
    let mut duration = Duration::from_secs(secs).saturating_add(warmup);
    while started.elapsed() < duration {
        match rx.try_recv() {
            Ok(PipelineEvent::Frame(mut f)) => {
                let elapsed = started.elapsed();
                let t = elapsed.as_secs_f64();
                if first_frame.is_none() && source == ProbeSource::Static {
                    duration = duration.saturating_add(elapsed);
                }
                if t - *first_frame.get_or_insert(t) < warmup.as_secs_f64() {
                    continue;
                }
                frames += 1;
                nal_stats.strip_filler(codec, &mut f.data);
                if f.is_keyframe {
                    keyframes += 1;
                    if keyframe_at.len() < 20 {
                        keyframe_at.push((t * 100.0).round() / 100.0);
                    }
                }
                if f.encode_us == 0 {
                    zero_timings += 1;
                } else {
                    encode_us.push(f.encode_us);
                }
            }
            Ok(PipelineEvent::Error { source, message }) => {
                error = Some(format!("{source}: {message}"));
                break;
            }
            Ok(PipelineEvent::Eos) => {
                error = Some("EOS".into());
                break;
            }
            Err(mpsc::error::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(2)),
            Err(mpsc::error::TryRecvError::Disconnected) => break,
        }
    }
    // 第一帧之后才算帧率和码率，管线启动的时间不算
    let span = started.elapsed().as_secs_f64() - first_frame.unwrap_or(0.0) - warmup.as_secs_f64();
    drop(pipe);
    if frames == 0 && attempt < MAX_ATTEMPTS && let Some(err) = &error {
        diag::log!("probe: {label}: attempt {attempt} ended before any frame ({err}), retrying");
        std::thread::sleep(Duration::from_millis(500));
        return run_encoder_attempt(choice, codec, source, height, fps, secs, attempt + 1);
    }
    if frames == 0 && source == ProbeSource::Static {
        let why = error.as_deref().unwrap_or("no frames after warmup");
        report(source, &label, format_args!("frames=0 attempts={attempt} error={why}"));
        return;
    }
    encode_us.sort_unstable();
    let pct = |p: f64| {
        encode_us.get(((encode_us.len() as f64 - 1.0) * p).round() as usize).map_or("-".into(), |v| {
            format!("{:.1}", f64::from(*v) / 1000.0)
        })
    };
    report(source, &label, format_args!(
        "frames={frames} fps={:.1} keyframes={keyframes} mbps={:.2} \
         payload_mbps={:.2} filler_mbps={:.2} nal_bytes={nal_stats} \
         encode_ms p50={} p95={} max={} frames_without_timing={zero_timings} first_frame_s={:.2} attempts={attempt}{}",
        frames as f64 / span.max(0.001),
        nal_stats.raw_bytes as f64 * 8.0 / 1e6 / span.max(0.001),
        (nal_stats.raw_bytes - nal_stats.filler_bytes) as f64 * 8.0 / 1e6 / span.max(0.001),
        nal_stats.filler_bytes as f64 * 8.0 / 1e6 / span.max(0.001),
        pct(0.5),
        pct(0.95),
        pct(1.0),
        first_frame.unwrap_or(-1.0),
        error.map(|e| format!(" error={e}")).unwrap_or_default()
    ));
    diag::log!("probe:   keyframes at seconds {keyframe_at:?}");
}

/// 仅使用固定测试图和正常串流的编码参数。只记录 NAL 类型和聚合统计，不保存码流。
pub fn probe_static_encoders(secs: u64) {
    diag::log!("probe: ==== static smpte75, 1440p60, 24000 kbps, 1 s warmup ====");
    for e in hardware_encoders() {
        diag::log!("probe: encoder {} = {} codecs={:?}", e.id(), e.label(), e.codecs);
        for &codec in &e.codecs {
            run_encoder(e, codec, ProbeSource::Static, 1440, 60, secs.max(1));
        }
    }
    diag::log!("probe: ==== done ====");
}

/// 跑完整个诊断。`secs` 是每个编码器每种格式跑多久。
pub fn probe_encoders(secs: u64) {
    let _logs = forward_gst_logs();
    diag::log!("probe: ==== GPUs and encoders ====");
    let encoders = available_encoders();
    for e in encoders {
        diag::log!("probe: encoder {} = {} codecs={:?}", e.id(), e.label(), e.codecs);
    }
    for d in available_decoders() {
        diag::log!("probe: decoder device {} = {}", d.device, d.adapter);
    }
    if let Some(auto) = crate::gpus::EncoderChoice::auto() {
        diag::log!("probe: automatic choice = {}", auto.id());
    }

    diag::log!("probe: ==== encoder properties ====");
    for e in encoders {
        for codec in &e.codecs {
            if let Some(name) = e.element(*codec) {
                dump_properties(&name);
            }
        }
    }

    diag::log!("probe: ==== bare encoder checks (1280x720 test pattern, 60 frames) ====");
    for e in encoders {
        bare_checks(e);
    }

    diag::log!("probe: ==== encode tests (test pattern, 1440p 90 fps, standard quality) ====");
    for e in encoders {
        for codec in &e.codecs {
            run_encoder(e, *codec, ProbeSource::Test, 1440, 90, secs);
        }
    }
    diag::log!("probe: ==== encode tests (desktop capture, 1440p 60 fps; move a window around for more frames) ====");
    for e in encoders {
        let codec = if e.codecs.contains(&Codec::Hevc) { Codec::Hevc } else { Codec::H264 };
        run_encoder(e, codec, ProbeSource::Desktop, 1440, 60, secs.min(6));
    }
    diag::log!("probe: ==== done ====");
}
