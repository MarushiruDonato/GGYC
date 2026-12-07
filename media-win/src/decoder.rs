//! Windows D3D11 H.264 / HEVC 硬件解码辅助（供本机 `ggyc bench` 与无界面验证使用）。

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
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
    pending_push: Arc<Mutex<HashMap<u64, (u32, u64, Instant)>>>,
    decoded_samples: Arc<Mutex<VecDeque<DecodeSample>>>,
    keyframe_needed: bool,
    finished: bool,
}

/// 一种编码格式的解码管线和它的拉取线程。
struct DecodeChain {
    codec: Codec,
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

/// (媒体类型, 解析器, 解码器)
fn decode_elements(codec: Codec) -> Option<(&'static str, &'static str, &'static str)> {
    match codec {
        Codec::H264 => Some(("video/x-h264", "h264parse", "d3d11h264dec")),
        Codec::Hevc => Some(("video/x-h265", "h265parse", "d3d11h265dec")),
        _ => None,
    }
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
        let (media, parser, dec) =
            decode_elements(codec).with_context(|| format!("Windows 端不支持解码 {codec}"))?;
        let pipe_str = format!(
            "appsrc name=src is-live=true format=time \
             caps=\"{media},stream-format=byte-stream,alignment=au\" ! \
             {parser} ! {dec} name=decoder ! \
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

        pipeline
            .set_state(gst::State::Playing)
            .context("启动 Windows 解码管线失败")?;

        let stop = Arc::new(AtomicBool::new(false));

        let pending_clone = self.pending_push.clone();
        let samples_clone = self.decoded_samples.clone();
        let stop_clone = stop.clone();

        let worker = std::thread::Builder::new()
            .name("ggyc-win-decode".into())
            .spawn(move || {
                while !stop_clone.load(Ordering::Relaxed) {
                    let Some(sample) =
                        appsink.try_pull_sample(gst::ClockTime::from_mseconds(25))
                    else {
                        if appsink.is_eos() {
                            break;
                        }
                        continue;
                    };
                    let decoded_at = Instant::now();
                    let Some(buf) = sample.buffer() else {
                        continue;
                    };
                    let pts_ns = buf.pts().map(|p| p.nseconds()).unwrap_or(0);
                    if let Some((frame_id, capture_ts_us, pushed_at)) =
                        pending_clone.lock().unwrap().remove(&pts_ns)
                    {
                        let decode_ms = decoded_at.saturating_duration_since(pushed_at).as_secs_f64()
                            * 1000.0;
                        samples_clone.lock().unwrap().push_back(DecodeSample {
                            frame_id,
                            capture_ts_us,
                            decode_ms,
                            decoded_at,
                        });
                    }
                }
            })
            .context("创建解码拉取线程失败")?;

        Ok(DecodeChain { codec, pipeline, appsrc, stop, worker: Some(worker) })
    }
}

impl DecodeChain {
    /// 送出 EOS 让解码器吐完剩余的帧，再停掉管线。
    fn finish(&mut self) {
        let _ = self.appsrc.end_of_stream();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Drop for DecodeChain {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl VideoSink for WinVideoDecoder {
    fn supported_codecs(&self) -> Vec<Codec> {
        [Codec::H264, Codec::Hevc]
            .into_iter()
            .filter(|c| {
                decode_elements(*c).is_some_and(|(_, parser, dec)| {
                    gst::ElementFactory::find(parser).is_some() && gst::ElementFactory::find(dec).is_some()
                })
            })
            .collect()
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
            if let Some(mut old) = self.chain.take() {
                old.finish();
            }
            self.chain = Some(self.build_chain(frame.codec)?);
        }
        let chain = self.chain.as_ref().expect("上面刚建好");
        let pts_ns = u64::from(frame.frame_id) * 1_000_000;
        {
            let mut map = self.pending_push.lock().unwrap();
            if map.len() > 240 {
                map.clear();
            }
            map.insert(pts_ns, (frame.frame_id, frame.capture_ts_us, Instant::now()));
        }
        let mut buf = gst::Buffer::from_mut_slice(frame.payload.to_vec());
        {
            let buf_ref = buf.get_mut().unwrap();
            buf_ref.set_pts(gst::ClockTime::from_nseconds(pts_ns));
            buf_ref.set_flags(gst::BufferFlags::MARKER);
        }
        chain
            .appsrc
            .push_buffer(buf)
            .map_err(|e| anyhow::anyhow!("appsrc push_buffer failed: {e:?}"))?;
        Ok(())
    }

    fn drain_decode_samples(&mut self) -> Vec<DecodeSample> {
        let mut q = self.decoded_samples.lock().unwrap();
        q.drain(..).collect()
    }

    fn finish(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        if let Some(mut chain) = self.chain.take() {
            chain.finish();
        }
        Ok(())
    }
}
