//! Windows D3D11 H.264 / HEVC 硬件解码辅助（供本机 `ggyc bench` 与无界面验证使用）。

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::{Context, Result};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app as gst_app;
use stream_client::{DecodeSample, VideoSink};
use stream_proto::{Codec, CompletedFrame};

/// 按收到的帧的编码格式解码；格式变了（只会发生在关键帧上）就换一条解码管线。
pub struct WinVideoDecoder {
    chain: Option<DecodeChain>,
    #[allow(clippy::type_complexity)] // 仅此一处用到，不值得单独起类型别名
    pending_push: Arc<Mutex<HashMap<u64, (u32, u64, Instant)>>>,
    decoded_samples: Arc<Mutex<VecDeque<DecodeSample>>>,
    keyframe_needed: bool,
    finished: bool,
}

/// 一种编码格式的解码管线。
struct DecodeChain {
    codec: Codec,
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
}

/// 窗口和无界面测试共用同一组媒体类型、解析器、解码器和属性。
/// H.264 用默认合规模式解 Apple 的实时流时，解码器可能多缓存十几帧。
pub(crate) fn decode_elements(codec: Codec) -> Option<(&'static str, &'static str, &'static str, &'static str)> {
    match codec {
        Codec::H264 => Some(("video/x-h264", "h264parse", "d3d11h264dec", "compliance=flexible")),
        Codec::Hevc => Some(("video/x-h265", "h265parse", "d3d11h265dec", "")),
        _ => None,
    }
}

/// 本机插件齐全、能解的格式。
pub(crate) fn supported_decode_codecs() -> Vec<Codec> {
    [Codec::H264, Codec::Hevc]
        .into_iter()
        .filter(|c| {
            decode_elements(*c).is_some_and(|(_, parser, dec, _)| {
                gst::ElementFactory::find(parser).is_some() && gst::ElementFactory::find(dec).is_some()
            })
        })
        .collect()
}

/// 解码管线开头的 `appsrc`：吃一帧一段的 Annex B 码流。
pub(crate) fn video_appsrc(media: &str) -> String {
    format!("appsrc name=src is-live=true format=time caps=\"{media},stream-format=byte-stream,alignment=au\"")
}

impl WinVideoDecoder {
    pub fn new() -> Result<Self> {
        let mut decoder = Self {
            chain: None,
            pending_push: Arc::new(Mutex::new(HashMap::new())),
            decoded_samples: Arc::new(Mutex::new(VecDeque::new())),
            keyframe_needed: false,
            finished: false,
        };
        // 先按默认的 H.264 建好，尽早暴露环境问题
        decoder.chain = Some(decoder.build_chain(Codec::H264)?);
        Ok(decoder)
    }

    fn build_chain(&self, codec: Codec) -> Result<DecodeChain> {
        let (media, parser, dec, dec_props) =
            decode_elements(codec).with_context(|| format!("Windows 端不支持解码 {codec}"))?;
        let src = video_appsrc(media);
        let pipe_str = format!(
            "{src} ! \
             {parser} ! {dec} name=decoder {dec_props} ! \
             appsink name=sink sync=false async=false max-buffers=4 drop=false emit-signals=false"
        );
        let element = gst::parse::launch(&pipe_str)
            .with_context(|| format!("创建 Windows 解码管线失败: {pipe_str}"))?;
        let pipeline = element
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("解码管线不是 GstPipeline"))?;

        let appsrc = pipeline
            .by_name("src")
            .context("找不到 appsrc")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow::anyhow!("src 不是 AppSrc"))?;
        let appsink = pipeline
            .by_name("sink")
            .context("找不到 appsink")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("sink 不是 AppSink"))?;

        let pending = self.pending_push.clone();
        let samples = self.decoded_samples.clone();
        appsink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let decoded_at = Instant::now();
                    let pts_ns = sample.buffer().and_then(|b| b.pts()).map_or(0, |p| p.nseconds());
                    if let Some((frame_id, capture_ts_us, pushed_at)) =
                        pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&pts_ns)
                    {
                        let decode_ms = decoded_at.saturating_duration_since(pushed_at).as_secs_f64() * 1000.0;
                        samples.lock().unwrap_or_else(|e| e.into_inner()).push_back(DecodeSample {
                            frame_id,
                            capture_ts_us,
                            decode_ms,
                            decoded_at,
                        });
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        crate::start_pipeline(&pipeline).context("启动 Windows 解码管线失败")?;
        Ok(DecodeChain { codec, pipeline, appsrc })
    }
}

/// 送出 EOS 后最多等这么久让解码器吐完剩余的帧。
const FINISH_TIMEOUT: gst::ClockTime = gst::ClockTime::from_seconds(2);

impl DecodeChain {
    /// 送出 EOS 让解码器吐完剩余的帧，再停掉管线。管线已经出错时 EOS 不会来，看到错误就不再等。
    fn finish(self) {
        let _ = self.appsrc.end_of_stream();
        let Some(bus) = self.pipeline.bus() else { return };
        match bus.timed_pop_filtered(FINISH_TIMEOUT, &[gst::MessageType::Eos, gst::MessageType::Error]) {
            Some(msg) => {
                if let gst::MessageView::Error(e) = msg.view() {
                    diag::warn!("win-decoder: pipeline error while draining: {}", e.error());
                }
            }
            None => diag::warn!("win-decoder: decoder did not drain after EOS, stopping"),
        }
    }
}

impl Drop for DecodeChain {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl VideoSink for WinVideoDecoder {
    fn supported_codecs(&self) -> Vec<Codec> {
        supported_decode_codecs()
    }

    fn take_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_needed)
    }

    fn push_encoded(&mut self, frame: &CompletedFrame) -> Result<()> {
        if self.chain.as_ref().is_none_or(|c| c.codec != frame.codec) {
            // 新格式的第一帧必须是关键帧，否则没法开始解码
            if !frame.is_keyframe {
                self.keyframe_needed = true;
                return Ok(());
            }
            if let Some(old) = self.chain.take() {
                old.finish();
            }
            self.chain = Some(self.build_chain(frame.codec)?);
        }
        let chain = self.chain.as_ref().expect("上面刚建好");
        let pts_ns = u64::from(frame.frame_id) * 1_000_000;
        {
            let mut map = self.pending_push.lock().unwrap_or_else(|e| e.into_inner());
            if map.len() > 240 {
                map.clear();
            }
            map.insert(pts_ns, (frame.frame_id, frame.capture_ts_us, Instant::now()));
        }
        let mut buf = gst::Buffer::from_slice(frame.payload.clone());
        {
            let buf_ref = buf.get_mut().unwrap();
            buf_ref.set_pts(gst::ClockTime::from_nseconds(pts_ns));
            buf_ref.set_flags(gst::BufferFlags::MARKER);
        }
        chain
            .appsrc
            .push_buffer(buf)
            .inspect_err(|_| { self.pending_push.lock().unwrap_or_else(|e| e.into_inner()).remove(&pts_ns); })
            .map_err(|e| anyhow::anyhow!("appsrc push_buffer failed: {e:?}"))?;
        Ok(())
    }

    fn drain_decode_samples(&mut self) -> Vec<DecodeSample> {
        let mut q = self.decoded_samples.lock().unwrap_or_else(|e| e.into_inner());
        q.drain(..).collect()
    }

    fn finish(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        if let Some(chain) = self.chain.take() {
            chain.finish();
        }
        Ok(())
    }
}
