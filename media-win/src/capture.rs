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
    CaptureApi, CaptureConfig, CaptureMode, CaptureSource, EncodedFrame, PipelineEvent,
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
    fn enumerate_monitors(&self) -> Vec<MonitorInfo> {
        enumerate_monitors()
    }

    fn supported_codecs(&self) -> Vec<Codec> {
        let has = |name: &str| gst::ElementFactory::find(name).is_some();
        let mut codecs = vec![Codec::H264];
        let hevc_encoder = match EncoderVendor::detect() {
            Some(EncoderVendor::Nvidia) => "nvd3d11h265enc",
            _ => "amfh265enc",
        };
        if has(hevc_encoder) && has("h265parse") {
            codecs.push(Codec::Hevc);
        }
        codecs
    }

    fn create_input_injector(&self) -> Option<Box<dyn stream_host::InputInjector>> {
        Some(Box::new(crate::input::WinInputInjector::new()))
    }

    fn start_audio_capture(
        &self,
        tx: tokio::sync::mpsc::Sender<bytes::Bytes>,
    ) -> Option<Box<dyn Send>> {
        match crate::audio::WinAudioCapture::start(tx) {
            Ok(capture) => Some(Box::new(capture)),
            Err(err) => {
                eprintln!("host: 启动系统声音采集失败: {err:#}");
                None
            }
        }
    }

    fn watch_cursor(
        &self,
        tx: tokio::sync::mpsc::UnboundedSender<stream_host::CursorUpdate>,
    ) -> Option<Box<dyn Send>> {
        Some(Box::new(crate::cursor::watch_cursor(tx)))
    }

    fn display_layout_fingerprint(&self) -> Vec<(isize, i32, i32, i32, i32)> {
        display_layout_fingerprint()
    }

    fn create(
        &self,
        config: &CaptureConfig,
        tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Box<dyn VideoPipeline>> {
        let pipe = WinCapturePipeline::start(config, tx)?;
        Ok(Box::new(pipe))
    }
}

/// 用哪家显卡的硬件编码器。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderVendor {
    /// AMD：自建的、打过补丁的 AMF 插件
    Amf,
    /// NVIDIA：GStreamer 官方的 NVENC 插件（直接吃 D3D11 纹理）
    Nvidia,
}

impl EncoderVendor {
    /// 看这台机器上哪个编码器能用。两个插件都只在找到对应显卡时才注册元素，所以看元素在不在就行。
    pub fn detect() -> Option<Self> {
        let has = |name: &str| gst::ElementFactory::find(name).is_some();
        if has("amfh264enc") {
            Some(Self::Amf)
        } else if has("nvd3d11h264enc") {
            Some(Self::Nvidia)
        } else {
            None
        }
    }
}

/// 给编码器设一个属性；这个版本的插件没有这个属性或者值不合法时只记日志，不让管线起不来。
///
/// NVIDIA 这条路是照着插件里的属性名写的，开发机上没有 N 卡，没法实跑，所以宁可少设一个属性也不能崩。
fn set_encoder_option(encoder: &gst::Element, name: &str, value: &str) {
    let Some(pspec) = encoder.find_property(name) else {
        diag::log!("capture: 编码器没有属性 {name}，跳过");
        return;
    };
    let applied = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        match <gst::glib::Value as gst::prelude::GstValueExt>::deserialize(value, pspec.value_type()) {
            Ok(v) => {
                encoder.set_property_from_value(name, &v);
                true
            }
            Err(_) => false,
        }
    }));
    if !matches!(applied, Ok(true)) {
        diag::log!("capture: 编码器属性 {name}={value} 没设上");
    }
}

/// NVIDIA 编码器的低延迟设置。
fn configure_nvidia(encoder: &gst::Element, bitrate_kbps: u32, max_qp: i32, gop_size: i32, fps: u8) {
    for (name, value) in [
        // 最快的预设加超低延迟调校：不排队、不回看，每进一帧就出一帧
        ("preset", "p1"),
        ("tune", "ultra-low-latency"),
        ("rc-mode", "cbr"),
        ("b-frames", "0"),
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
    // 缓冲只留一帧的量：编码器就不会为了画质把某一帧编得特别大（否则画面变化大时超码率，表现为"慢动作"）
    let vbv_kbits = (bitrate_kbps / u32::from(fps.max(1))).max(1);
    for (name, value) in [
        ("bitrate", bitrate_kbps.to_string()),
        ("max-bitrate", bitrate_kbps.to_string()),
        ("vbv-buffer-size", vbv_kbits.to_string()),
        ("gop-size", gop_size.to_string()),
        ("qp-max-i", max_qp.to_string()),
        ("qp-max-p", max_qp.to_string()),
    ] {
        set_encoder_option(encoder, name, &value);
    }
}

pub struct WinCapturePipeline {
    pipeline: gst::Pipeline,
    /// 桌面采集元素（测试源时没有），用于运行中切换是否画光标
    capture: Option<gst::Element>,
    encoder: gst::Element,
    vendor: EncoderVendor,
    codec: Codec,
    format_filter: gst::Element,
    current_bitrate_kbps: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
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

impl WinCapturePipeline {
    pub fn start(config: &CaptureConfig, tx: mpsc::Sender<PipelineEvent>) -> Result<Self> {
        if !config.profile.is_valid() {
            bail!("不支持的档位: {:?}", config.profile);
        }
        let width = config
            .profile
            .width()
            .context("无法解析视频宽度")?;
        let height = config.profile.height;
        let fps = config.profile.fps;
        let bitrate_kbps = config
            .profile
            .target_bitrate_kbps(config.bitrate_override_kbps);
        let max_qp = config.profile.max_qp(config.max_qp_override);
        let gop_size = gop_size_for(fps, config.keyframe_interval_secs);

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
                "videotestsrc is-live=true pattern=ball ! video/x-raw,width=1920,height=1080 ! d3d11upload"
                    .to_string()
            }
        };

        let codec = config.profile.codec;
        let vendor =
            EncoderVendor::detect().context("这台机器上没有可用的硬件编码器（需要 AMD 或 NVIDIA 显卡）")?;
        // 两种编码都不用 B 帧（AMF 的 HEVC 编码器本来就没有），保证每进一帧就出一帧
        let encode_desc = match (vendor, codec) {
            // NVIDIA 的属性在管线建好之后逐个设（见 configure_nvidia）
            (EncoderVendor::Nvidia, Codec::H264) => "nvd3d11h264enc name=encoder ! \
                 video/x-h264,stream-format=byte-stream,alignment=au ! \
                 h264parse name=parse config-interval=-1"
                .to_string(),
            (EncoderVendor::Nvidia, Codec::Hevc) => "nvd3d11h265enc name=encoder ! \
                 video/x-h265,profile=main,stream-format=byte-stream,alignment=au ! \
                 h265parse name=parse config-interval=-1"
                .to_string(),
            (EncoderVendor::Amf, Codec::H264) => format!(
                "amfh264enc name=encoder usage=ultra-low-latency b-frames=0 gop-size={gop_size} bitrate={bitrate_kbps} max-qp={max_qp} ! \
                 video/x-h264,profile=constrained-baseline,stream-format=byte-stream,alignment=au ! \
                 h264parse name=parse config-interval=-1"
            ),
            // profile=main 同时把输入限定为 8 位 NV12（编码器也接受 10 位 P010）
            (EncoderVendor::Amf, Codec::Hevc) => format!(
                "amfh265enc name=encoder usage=ultra-low-latency gop-size={gop_size} bitrate={bitrate_kbps} max-qp-i={max_qp} max-qp-p={max_qp} ! \
                 video/x-h265,profile=main,stream-format=byte-stream,alignment=au ! \
                 h265parse name=parse config-interval=-1"
            ),
            (_, other) => bail!("Windows 主机不支持 {other} 编码"),
        };
        let pipeline_str = format!(
            "{source_desc} ! d3d11convert name=convert ! \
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
        if vendor == EncoderVendor::Nvidia {
            configure_nvidia(&encoder, bitrate_kbps, max_qp, gop_size, fps);
        }
        diag::log!("capture: 编码器 {vendor:?}，{codec}，{bitrate_kbps} kbps");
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

        if let Some(convert_sink_pad) = convert.static_pad("sink") {
            let pending_clone = pending_raw.clone();
            let conv_weak = convert.downgrade();
            convert_sink_pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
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
                    if let Some((start_at, cap_us)) = pending_clone.lock().unwrap().remove(&key) {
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
                                        message: e.error().to_string(),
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
                            send_event(&tx, &stop_clone, PipelineEvent::Eos);
                            return;
                        }
                        continue;
                    };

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
                        capture_ts_us: pts_ns / 1000,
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
            pipeline,
            encoder,
            vendor,
            codec,
            format_filter,
            current_bitrate_kbps: Arc::new(AtomicU32::new(bitrate_kbps)),
            stop,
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
        let fps = profile.fps;
        let bitrate = profile.target_bitrate_kbps(bitrate_override_kbps);
        let max_qp = profile.max_qp(max_qp_override);
        let gop_size = gop_size_for(fps, keyframe_interval_secs);

        if profile.codec != self.codec {
            bail!("换编码格式需要重建管线");
        }
        // 各个编码器的属性名和类型都不一样
        match (self.vendor, self.codec) {
            (EncoderVendor::Nvidia, _) => configure_nvidia_rate(&self.encoder, bitrate, max_qp, gop_size, fps),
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
        self.current_bitrate_kbps.store(bitrate, Ordering::Relaxed);

        let caps_str = format!(
            "video/x-raw(memory:D3D11Memory),width={width},height={height},framerate={fps}/1,pixel-aspect-ratio=1/1"
        );
        let new_caps = caps_str
            .parse::<gst::Caps>()
            .map_err(|_| anyhow::anyhow!("解析 caps 失败: {caps_str}"))?;
        self.format_filter.set_property("caps", &new_caps);
        send_force_keyframe(&self.encoder);
        Ok(())
    }

    fn force_keyframe(&self) -> Result<()> {
        send_force_keyframe(&self.encoder);
        Ok(())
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
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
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
            return Some((src, e.error().to_string()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use super::*;
    use crate::{WinVideoDecoder, init_gstreamer};
    use stream_client::VideoSink;
    use stream_proto::{CompletedFrame, Quality};

    fn plugin_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("native/build/plugins")
    }

    /// 按名字设编码器属性：有的设上，没有的、值不对的跳过，都不能崩。
    #[test]
    fn encoder_options_are_set_when_present_and_skipped_otherwise() {
        init_gstreamer(&plugin_dir()).unwrap();
        let encoder = gst::ElementFactory::make("amfh265enc").build().unwrap();
        set_encoder_option(&encoder, "bitrate", "4321");
        assert_eq!(encoder.property::<u32>("bitrate"), 4321);
        set_encoder_option(&encoder, "usage", "ultra-low-latency");
        set_encoder_option(&encoder, "no-such-property", "1");
        set_encoder_option(&encoder, "bitrate", "not-a-number");
        set_encoder_option(&encoder, "usage", "no-such-preset");
        assert_eq!(encoder.property::<u32>("bitrate"), 4321);
    }

    #[tokio::test]
    async fn videotestsrc_amf_h264_encode_and_d3d11_decode_and_switch() {
        encode_decode_and_switch(Codec::H264).await;
    }

    #[tokio::test]
    async fn videotestsrc_amf_hevc_encode_and_d3d11_decode_and_switch() {
        init_gstreamer(&plugin_dir()).unwrap();
        assert!(WinPipelineFactory.supported_codecs().contains(&Codec::Hevc));
        encode_decode_and_switch(Codec::Hevc).await;
    }

    async fn encode_decode_and_switch(codec: Codec) {
        init_gstreamer(&plugin_dir()).unwrap();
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
                            capture_ts_us: f.capture_ts_us,
                            codec,
                            is_keyframe: f.is_keyframe,
                            payload: f.data,
                            first_packet_at: Instant::now(),
                            completed_at: Instant::now(),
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
