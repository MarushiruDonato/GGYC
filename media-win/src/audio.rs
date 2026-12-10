//! Windows 系统声音采集：WASAPI 环回 → Opus 编码。
//!
//! 采集的是默认播放设备正在播放的声音（本机照常出声）。每个 Opus 帧 10 ms，
//! 约 160 字节，一个 QUIC 数据报就能装下。
//! 2026-12-09 试过 5 ms 一帧：整条声音链路只快约 5 ms，音质（频谱偏差）略差，包数翻倍，已改回。

use anyhow::{Context, Result};
use bytes::Bytes;
use gstreamer::{self as gst, prelude::*};
use gstreamer_app as gst_app;
use tokio::sync::mpsc;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_FRAME_MS: u32 = 10;
const AUDIO_BITRATE_BPS: u32 = 128_000;

/// 采集管线的句柄：丢弃后停止采集。
pub struct WinAudioCapture {
    pipeline: gst::Pipeline,
}

impl WinAudioCapture {
    /// 开始采集。编码好的 Opus 帧逐个送进 `tx`；接收端来不及取时丢弃新帧（声音宁可断一下也不能越积越晚）。
    pub fn start(tx: mpsc::Sender<Bytes>) -> Result<Self> {
        // restricted-lowdelay：编码器自身的延迟从 6.5 ms 降到 2.5 ms
        let desc = format!(
            "wasapi2src name=capture loopback=true low-latency=true ! \
             audioconvert ! audioresample ! \
             audio/x-raw,rate={AUDIO_SAMPLE_RATE},channels={AUDIO_CHANNELS} ! \
             opusenc bitrate={AUDIO_BITRATE_BPS} frame-size={AUDIO_FRAME_MS} audio-type=restricted-lowdelay \
             bitrate-type=cbr ! \
             appsink name=sink sync=false async=false max-buffers=8 drop=true emit-signals=false"
        );
        let pipeline = gst::parse::launch(&desc)
            .with_context(|| format!("创建系统声音采集管线失败: {desc}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("launch 结果不是 GstPipeline"))?;
        let sink = pipeline
            .by_name("sink")
            .context("找不到音频 appsink")?
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("sink 不是 AppSink"))?;

        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some(buffer) = sample.buffer()
                        && let Ok(map) = buffer.map_readable()
                        && !map.is_empty()
                    {
                        // 会话已经结束（接收端关闭）时停止这条流
                        if let Err(mpsc::error::TrySendError::Closed(_)) =
                            tx.try_send(Bytes::copy_from_slice(&map))
                        {
                            return Err(gst::FlowError::Eos);
                        }
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        // 出错（例如播放设备被拔掉）时只打日志：没有声音不应该影响画面和键鼠
        if let Some(bus) = pipeline.bus() {
            bus.set_sync_handler(|_, msg| {
                if let gst::MessageView::Error(e) = msg.view() {
                    let src = e.src().map(|s| s.name().to_string()).unwrap_or_default();
                    eprintln!("host: 系统声音采集出错 [{src}]: {}", e.error());
                }
                gst::BusSyncReply::Drop
            });
        }

        pipeline
            .set_state(gst::State::Playing)
            .context("启动系统声音采集失败")?;
        Ok(Self { pipeline })
    }
}

impl Drop for WinAudioCapture {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用测试音源走一遍同样的编码设置，确认帧长是 `AUDIO_FRAME_MS` 且能装进一个数据报。
    #[test]
    fn opus_frames_are_small_and_frame_sized() {
        gst::init().unwrap();
        let desc = format!(
            "audiotestsrc num-buffers=50 samplesperbuffer=480 ! \
             audio/x-raw,rate={AUDIO_SAMPLE_RATE},channels={AUDIO_CHANNELS} ! \
             opusenc bitrate={AUDIO_BITRATE_BPS} frame-size={AUDIO_FRAME_MS} audio-type=restricted-lowdelay \
             bitrate-type=cbr ! appsink name=sink sync=false"
        );
        let pipeline = gst::parse::launch(&desc).unwrap().downcast::<gst::Pipeline>().unwrap();
        let sink = pipeline.by_name("sink").unwrap().downcast::<gst_app::AppSink>().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let mut frames = 0;
        while let Ok(sample) = sink.pull_sample() {
            let buffer = sample.buffer().unwrap();
            assert!(buffer.size() > 0 && buffer.size() <= 400, "帧大小 {}", buffer.size());
            frames += 1;
        }
        pipeline.set_state(gst::State::Null).unwrap();
        // 输入 50 个 10 ms 的缓冲（共 0.5 秒），应得到 500 / AUDIO_FRAME_MS 帧左右
        let want = (500 / AUDIO_FRAME_MS) as i32;
        assert!((want - 2..=want + 2).contains(&frames), "编码出 {frames} 帧，应为 {want} 左右");
    }
}
