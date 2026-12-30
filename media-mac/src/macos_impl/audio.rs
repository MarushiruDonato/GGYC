//! Mac 音频输出。用序号排好的 PTS 已经含有抖动缓冲和声音偏移。
//! 不再让 GStreamer 叠加 appsrc、输出环形缓冲和处理期限的延迟。

use super::Timing;
use anyhow::{Context, Result, bail};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app as gst_app;
use std::time::{Duration, Instant};
use stream_client::audio::{AudioFrame, AudioJitter, AudioLimits, opus_packet_duration};

pub(super) struct AudioPlayback {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    jitter: AudioJitter,
    next_log: Instant,
}

impl AudioPlayback {
    pub(super) fn new(timing: &Timing) -> Result<Self> {
        // 10 ms 一包。为最长 450 ms 的画面缓冲和 300 ms 的手动延后留空间。
        // 设备失速时也不能阻塞负责收视频包的线程。
        let desc = "appsrc name=asrc is-live=true format=time do-timestamp=false min-latency=0 \
                    max-buffers=100 leaky-type=downstream \
                    caps=\"audio/x-opus,channel-mapping-family=(int)0,channels=(int)2,rate=(int)48000\" ! \
                    opusdec plc=true ! audioconvert ! audioresample ! \
                    osxaudiosink name=output sync=true buffer-time=20000 latency-time=5000 processing-deadline=0";
        let pipeline = gst::parse::launch(desc)
            .context("创建音频播放管线失败")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("音频管线不是 GstPipeline"))?;
        let appsrc = pipeline
            .by_name("asrc")
            .context("找不到音频 appsrc")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow::anyhow!("asrc 不是 AppSrc"))?;
        pipeline.set_latency(Some(gst::ClockTime::ZERO));
        if let Err(e) = pipeline.set_state(gst::State::Playing) {
            let _ = pipeline.set_state(gst::State::Null);
            bail!("启动音频播放失败: {e:?}");
        }
        let mut playback = Self {
            pipeline,
            appsrc,
            jitter: AudioJitter::new(AudioLimits::CORE_AUDIO),
            next_log: Instant::now() + Duration::from_secs(1),
        };
        playback.sync_timing(timing);
        Ok(playback)
    }

    pub(super) fn sync_timing(&mut self, timing: &Timing) {
        self.jitter.set_floor(Some(timing.playout));
        self.jitter.set_extra(timing.audio_extra());
    }

    pub(super) fn push(&mut self, seq: u32, payload: &[u8]) -> Result<()> {
        if let Some(bus) = self.pipeline.bus()
            && let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
            && let gst::MessageView::Error(e) = msg.view()
        {
            bail!("音频播放出错: {}", e.error());
        }
        let Some(dur) = opus_packet_duration(payload) else {
            return Ok(());
        };
        let t = self
            .pipeline
            .current_running_time()
            .unwrap_or(gst::ClockTime::ZERO);
        let now = Duration::from_nanos(t.nseconds());
        let frames = self.jitter.push(seq, payload, dur, now);
        self.play(frames, now)
    }

    /// 没有新包时也要定期调用，见 [`AudioJitter::poll`]。
    pub(super) fn poll(&mut self) -> Result<()> {
        let t = self
            .pipeline
            .current_running_time()
            .unwrap_or(gst::ClockTime::ZERO);
        let now = Duration::from_nanos(t.nseconds());
        let frames = self.jitter.poll(now);
        self.play(frames, now)
    }

    fn play(&mut self, frames: Vec<AudioFrame>, now: Duration) -> Result<()> {
        let Some(pts) = frames.last().map(|f| f.pts) else {
            return Ok(());
        };
        for frame in frames {
            // 没收到的一段发 GAP 事件，opusdec 收到后按时长补声音（空缓冲会被它忽略）
            if frame.payload.is_empty() {
                let gap = gst::event::Gap::builder(gst::ClockTime::from_nseconds(
                    frame.pts.as_nanos() as u64,
                ))
                .duration(gst::ClockTime::from_nseconds(frame.dur.as_nanos() as u64))
                .build();
                if !self.appsrc.send_event(gap) {
                    bail!("音频 GAP 事件没有送进管线");
                }
                continue;
            }
            let mut buffer = gst::Buffer::from_slice(frame.payload);
            {
                let b = buffer.get_mut().unwrap();
                b.set_pts(gst::ClockTime::from_nseconds(frame.pts.as_nanos() as u64));
                b.set_duration(gst::ClockTime::from_nseconds(frame.dur.as_nanos() as u64));
                if frame.discont {
                    b.set_flags(gst::BufferFlags::DISCONT);
                }
            }
            self.appsrc
                .push_buffer(buffer)
                .map_err(|e| anyhow::anyhow!("音频 push_buffer 失败: {e:?}"))?;
        }
        if Instant::now() >= self.next_log {
            self.next_log = Instant::now() + Duration::from_secs(5);
            self.log_timing(pts.saturating_sub(now));
        }
        Ok(())
    }

    fn log_timing(&self, lead: Duration) {
        let stats = self.jitter.stats();
        diag::log!(
            "mac-client: audio target_ms={} pts_lead_ms={:.1} queued={} late_rebase={} backlog_drop={} old_drop={} reordered={} concealed={} resync={}",
            self.jitter.target().as_millis(),
            lead.as_secs_f64() * 1000.,
            self.appsrc.property::<u64>("current-level-buffers"),
            stats.rebased_late,
            stats.dropped_backlog,
            stats.dropped_old,
            stats.reordered,
            stats.concealed,
            stats.resynced,
        );
    }
}

impl Drop for AudioPlayback {
    fn drop(&mut self) {
        let stats = self.jitter.stats();
        diag::log!(
            "mac-client: audio end pushed={} late_rebase={} backlog_drop={} old_drop={} reordered={} concealed={} resync={} max_target_ms={} final_target_ms={}",
            stats.pushed,
            stats.rebased_late,
            stats.dropped_backlog,
            stats.dropped_old,
            stats.reordered,
            stats.concealed,
            stats.resynced,
            stats.max_target_ms,
            self.jitter.target().as_millis(),
        );
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 使用系统默认声音输出，仅送静音 Opus，不打开麦克风。
    #[test]
    #[ignore = "requires a CoreAudio output device and GStreamer plugins"]
    fn silent_output_uses_bounded_queue() -> Result<()> {
        gst::init()?;
        let mut playback = AudioPlayback::new(&Timing::default())?;
        let out = playback.pipeline.by_name("output").unwrap();
        let mut levels = vec![];
        let start = Instant::now();
        // 在本机复现 WASAPI 每 20 ms 采集一次、一次输出两个 10 ms 包的节奏。
        for i in 0..150 {
            std::thread::sleep(
                (start + Duration::from_millis(i * 20)).saturating_duration_since(Instant::now()),
            );
            for seq in [i * 2, i * 2 + 1] {
                playback.push(seq as u32, &[0xf4, 0xff, 0xfe])?;
            }
            if i > 25 {
                levels.push(playback.appsrc.property::<u64>("current-level-buffers"));
            }
        }
        std::thread::sleep(Duration::from_millis(120));
        let stats = out.property::<gst::Structure>("stats");
        levels.sort_unstable();
        let median = levels[levels.len() / 2];
        let p95 = levels[levels.len() * 95 / 100];
        let rendered = stats.get::<u64>("rendered").unwrap();
        eprintln!(
            "silent playback: queue median={median} p95={p95} rendered={rendered} {:?}",
            playback.jitter.stats()
        );
        assert!(rendered > 270, "{stats:?}");
        assert!(median <= 5);
        assert_eq!(playback.appsrc.property::<u64>("current-level-buffers"), 0);
        Ok(())
    }
}
