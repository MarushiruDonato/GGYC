//! Windows D3D11 H.264 硬件解码辅助（供本机 `ggyc bench` 与无界面验证使用）。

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
use stream_proto::CompletedFrame;

pub struct WinH264Decoder {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    pending_push: Arc<Mutex<HashMap<u64, (u32, u64, Instant)>>>,
    decoded_samples: Arc<Mutex<VecDeque<DecodeSample>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    finished: bool,
}

impl WinH264Decoder {
    pub fn new() -> Result<Self> {
        let pipe_str = "appsrc name=src is-live=true format=time \
                        caps=\"video/x-h264,stream-format=byte-stream,alignment=au\" ! \
                        h264parse ! d3d11h264dec name=decoder ! \
                        appsink name=sink sync=false async=false max-buffers=4 drop=false emit-signals=false";
        let element = gst::parse::launch(pipe_str)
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

        let pending_push: Arc<Mutex<HashMap<u64, (u32, u64, Instant)>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let decoded_samples: Arc<Mutex<VecDeque<DecodeSample>>> =
            Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let pending_clone = pending_push.clone();
        let samples_clone = decoded_samples.clone();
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

        Ok(Self {
            pipeline,
            appsrc,
            pending_push,
            decoded_samples,
            stop,
            worker: Some(worker),
            finished: false,
        })
    }
}

impl VideoSink for WinH264Decoder {
    fn push_encoded(&mut self, frame: &CompletedFrame) -> Result<()> {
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
        self.appsrc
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
        let _ = self.appsrc.end_of_stream();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = self.pipeline.set_state(gst::State::Null);
        Ok(())
    }
}

impl Drop for WinH264Decoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
