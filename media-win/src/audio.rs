//! Windows 系统声音采集：WASAPI 环回 → Opus 编码。
//!
//! 采集的是默认播放设备正在播放的声音（本机照常出声）。每个 Opus 帧 10 ms，
//! 约 160 字节，一个 QUIC 数据报就能装下。
//!
//! **防声音回环**：本机同时在播放别人传来的声音（本机也在远程控制别的电脑）时，普通环回会把这些声音
//! 一起采进来再传出去：本机连本机、A → B → A 这样绕回来时就是自己的声音无限回授。所以采集时用
//! 进程环回的“排除”模式，把负责播放远程声音的 GGYC 进程（及其子进程）播的声音排除掉，
//! 见 [`set_playback_pid`]。系统不支持进程环回（Windows 10 2004 之前）时退回普通环回，
//! [`process_loopback_supported`] 为 false，由界面另做兜底。
//! 2026-12-09 试过 5 ms 一帧：整条声音链路只快约 5 ms，音质（频谱偏差）略差，包数翻倍，已改回。

use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{Context, Result};
use bytes::Bytes;
use gstreamer::{self as gst, prelude::*};
use gstreamer_app as gst_app;
use tokio::sync::mpsc;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_FRAME_MS: u32 = 10;
const AUDIO_BITRATE_BPS: u32 = 128_000;

/// 负责播放远程声音的进程；0 表示就是本进程（界面里的被控端和播放在同一个进程）。
static PLAYBACK_PID: AtomicU32 = AtomicU32::new(0);

/// 告诉采集端哪个进程在播放远程声音（系统服务的代理进程里由界面进程告知），采集时排除它。
/// 会话检测到 PID 改变后只重启声音采集。
pub fn set_playback_pid(pid: u32) {
    PLAYBACK_PID.store(pid, Ordering::Relaxed);
}

/// 采集时要排除的进程。
pub(crate) fn playback_pid() -> u32 {
    match PLAYBACK_PID.load(Ordering::Relaxed) {
        0 => std::process::id(),
        pid => pid,
    }
}

/// 这台电脑能不能用进程环回排除指定进程的声音（`wasapi2src` 只在系统支持时才有这个属性）。
pub fn process_loopback_supported() -> bool {
    gst::ElementFactory::make("wasapi2src")
        .build()
        .is_ok_and(|el| el.find_property("loopback-mode").is_some())
}

/// 采集管线的句柄：丢弃后停止采集。
pub struct WinAudioCapture {
    pipeline: gst::Pipeline,
    /// 采集时排除了哪个进程播放的声音（退回普通环回时为 None）
    excluding: Option<u32>,
}

impl WinAudioCapture {
    /// 开始采集。编码好的 Opus 帧逐个送进 `tx`；接收端来不及取时丢弃新帧（声音宁可断一下也不能越积越晚）。
    pub fn start(tx: mpsc::Sender<Bytes>) -> Result<Self> {
        let target = process_loopback_supported().then(playback_pid);
        let (mut capture, excluding) = select_loopback(target, |source| Self::start_with(source, tx.clone()))?;
        capture.excluding = excluding;
        Ok(capture)
    }

    fn start_with(source: &str, tx: mpsc::Sender<Bytes>) -> Result<Self> {
        // restricted-lowdelay：编码器自身的延迟从 6.5 ms 降到 2.5 ms
        let desc = format!(
            "{source} ! \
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
                    diag::warn!("host: 系统声音采集出错 [{src}]: {}", e.error());
                }
                gst::BusSyncReply::Drop
            });
        }

        crate::start_pipeline(&pipeline).context("启动系统声音采集失败")?;
        Ok(Self { pipeline, excluding: None })
    }

    /// 采集时排除了哪个进程播放的声音；退回普通环回（可能回声）时为 None。
    pub fn excluding(&self) -> Option<u32> {
        self.excluding
    }
}

// Keep the actual mode with the capture so the fallback cannot report a stale PID.
fn select_loopback<T>(target: Option<u32>, mut launch: impl FnMut(&str) -> Result<T>) -> Result<(T, Option<u32>)> {
    const SOURCE: &str = "wasapi2src name=capture loopback=true low-latency=true";
    if let Some(pid) = target.filter(|pid| *pid != 0) {
        let source = format!("{SOURCE} loopback-mode=exclude-process-tree loopback-target-pid={pid}");
        match launch(&source) {
            Ok(capture) => {
                diag::log!("host-audio: capturing system sound, excluding playback process {pid}");
                return Ok((capture, Some(pid)));
            }
            Err(err) => diag::warn!(
                "host-audio: cannot exclude process {pid}, plain loopback may echo: {err:#}"
            ),
        }
    } else {
        diag::warn!("host-audio: process loopback unavailable, using plain loopback");
    }
    Ok((launch(SOURCE)?, None))
}

impl Drop for WinAudioCapture {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 支持进程环回的系统上，采集要排除播放远程声音的进程（默认是本进程），不能退回普通环回。
    #[test]
    fn capture_excludes_playback_process() {
        gst::init().unwrap();
        if !process_loopback_supported() {
            eprintln!("系统不支持进程环回，跳过");
            return;
        }
        let (tx, _rx) = mpsc::channel(8);
        let capture = WinAudioCapture::start(tx).unwrap();
        assert_eq!(capture.excluding(), Some(std::process::id()));
    }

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

    #[test]
    fn loopback_uses_the_supplied_pid_and_reports_actual_fallback() {
        let (src, pid) = select_loopback(Some(123), |s| Ok(s.to_string())).unwrap();
        assert_eq!(pid, Some(123));
        assert!(src.contains("loopback-target-pid=123"));
        for target in [Some(456), Some(0), None] {
            let mut calls = 0;
            let (source, pid) = select_loopback(target, |source| {
                calls += 1;
                anyhow::ensure!(!source.contains("loopback-target-pid"), "process has exited");
                Ok(source.to_string())
            }).unwrap();
            assert_eq!(calls, if target == Some(456) { 2 } else { 1 });
            assert_eq!(pid, None);
            assert!(!source.contains("exclude-process-tree"));
        }
        assert!(select_loopback::<()>(Some(23), |_| anyhow::bail!("no sound device")).is_err());
    }
}
