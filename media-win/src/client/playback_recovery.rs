//! 每个会话窗口独立记录播放失败和已尝试的显卡。视频恢复不重启主界面或其他会话。

use std::time::{Duration, Instant};

const MAX_RESETS: u8 = 3;
const STABLE: Duration = Duration::from_secs(5);
const WAIT_LIMIT: Duration = Duration::from_secs(25);

#[derive(Default)]
pub(super) struct PlaybackRecovery {
    resets: u8,
    tried: Vec<u32>,
    pub(super) prefer_d3d11: bool,
    /// D3D12 解码直接上屏出过错，这次会话不再用
    pub(super) direct_failed: bool,
    stable_since: Option<Instant>,
    waiting_since: Option<Instant>,
    last_frame: Option<Instant>,
}

impl PlaybackRecovery {
    pub(super) fn start() -> Self {
        Self { waiting_since: Some(Instant::now()), ..Self::default() }
    }

    pub(super) fn waiting(&mut self, now: Instant) {
        self.waiting_since.get_or_insert(now);
        self.stable_since = None;
    }

    /// 数据还在来，只是线路太差凑不齐画面：时限重新算。本机解码坏了的不走这里，仍按时限结束。
    pub(super) fn network_starved(&mut self, now: Instant) {
        if let Some(since) = self.waiting_since.as_mut() {
            *since = now;
        }
    }

    pub(super) fn stalled(&self, now: Instant) -> bool {
        self.last_frame.is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(3))
    }

    pub(super) fn expired(&self, now: Instant) -> bool {
        self.waiting_since.is_some_and(|t| now.saturating_duration_since(t) >= WAIT_LIMIT)
    }

    /// 首个有效的解码样本才撤掉提示，管线成功打开还不够。
    pub(super) fn decoded(&mut self, now: Instant) -> bool {
        self.last_frame = Some(now);
        let first = self.waiting_since.take().is_some();
        let since = self.stable_since.get_or_insert(now);
        if self.resets > 0 && now.saturating_duration_since(*since) >= STABLE {
            self.resets = 0;
            self.tried.clear();
        }
        first
    }

    /// 直接上屏出错：同一块显卡改走经内存中转的老路。只会发生一次，不占重建次数。
    pub(super) fn give_up_direct(&mut self) {
        self.direct_failed = true;
        self.waiting(Instant::now());
    }

    /// 第一次重建当前解码器并改用 D3D11 输出。再次失败，换用支持当前格式的其他 GPU。
    /// 外层 None 表示已耗尽重建次数，内层 None 是默认显卡。
    pub(super) fn retry(&mut self, current: Option<u32>, available: impl Iterator<Item = u32>) -> Option<Option<u32>> {
        if self.resets >= MAX_RESETS {
            return None;
        }
        self.resets += 1;
        self.waiting(Instant::now());
        self.prefer_d3d11 = true;
        if self.resets == 1 {
            return Some(current);
        }
        self.tried.push(current.unwrap_or(0));
        let mut remaining = available.filter(|id| !self.tried.contains(id));
        let next = remaining.next().map(|id| (id != 0).then_some(id));
        Some(next.unwrap_or(current))
    }
}

/// 个别驱动在交换链失效后只打日志，不会向播放管线发出错误。只有持续解码却
/// 没有新渲染帧时才算输出卡住，最小化、网络暂停、解码卡住都不由这里判定。
#[derive(Default)]
pub(super) struct RenderProgress {
    last: Option<u64>,
    stalled_since: Option<Instant>,
}

impl RenderProgress {
    pub(super) fn stalled(&mut self, now: Instant, rendered: u64, decoding: bool) -> bool {
        if self.last.replace(rendered) != Some(rendered) || !decoding {
            self.stalled_since = None;
            return false;
        }
        now.saturating_duration_since(*self.stalled_since.get_or_insert(now)) >= Duration::from_secs(2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_are_local_bounded_and_require_stable_playback_to_reset() {
        let mut a = PlaybackRecovery::start();
        let mut b = PlaybackRecovery::start();
        let gpus = || [0, 1, 2].into_iter();
        assert_eq!(a.retry(None, gpus()), Some(None));
        assert!(a.prefer_d3d11 && !b.prefer_d3d11);
        assert_eq!(a.retry(None, gpus()), Some(Some(1)));
        assert_eq!(a.retry(Some(1), gpus()), Some(Some(2)));
        let now = Instant::now();
        assert!(a.decoded(now));
        assert!(a.retry(Some(2), gpus()).is_none());
        assert!(!a.decoded(now + STABLE));
        assert_eq!(a.retry(Some(2), gpus()), Some(Some(2)));
        assert_eq!(b.retry(Some(1), gpus()), Some(Some(1)));
        assert_eq!(b.retry(Some(1), gpus()), Some(None));
    }

    #[test]
    fn giving_up_direct_output_does_not_use_up_retries() {
        let mut r = PlaybackRecovery::start();
        r.give_up_direct();
        assert!(r.direct_failed && !r.prefer_d3d11);
        for _ in 0..MAX_RESETS {
            assert!(r.retry(None, [0, 1, 2].into_iter()).is_some());
        }
        assert!(r.retry(None, [0, 1, 2].into_iter()).is_none());
        r.decoded(Instant::now());
        r.decoded(Instant::now() + STABLE);
        assert!(r.direct_failed, "稳定播放后也不该再试，不然会反复出错");
    }

    #[test]
    fn repeated_notifications_do_not_extend_a_black_screen_forever() {
        let mut r = PlaybackRecovery::start();
        let now = Instant::now();
        r.waiting(now + WAIT_LIMIT);
        assert!(r.expired(now + WAIT_LIMIT));
        assert!(r.decoded(now + WAIT_LIMIT));
        assert!(!r.expired(now + WAIT_LIMIT * 2));
        assert!(r.stalled(now + WAIT_LIMIT * 2));
    }

    #[test]
    fn a_slow_link_that_still_delivers_data_does_not_end_the_session() {
        let mut r = PlaybackRecovery::start();
        let now = Instant::now();
        r.network_starved(now + WAIT_LIMIT);
        assert!(!r.expired(now + WAIT_LIMIT + STABLE));
        // 之后连数据也没有了，照常到时限
        assert!(r.expired(now + WAIT_LIMIT * 2));
        r.decoded(now + WAIT_LIMIT * 2);
        r.network_starved(now + WAIT_LIMIT * 2);
        assert!(!r.expired(now + WAIT_LIMIT * 4), "正常播放时不该开始计时");
    }

    #[test]
    fn renderer_needs_continuous_decode_without_progress() {
        let mut r = RenderProgress::default();
        let now = Instant::now();
        let mut check = |t, count, decoding| r.stalled(now + Duration::from_secs(t), count, decoding);
        assert!(!check(0, 7, true));
        assert!(!check(1, 7, true));
        assert!(!check(4, 7, false));
        assert!(!check(5, 7, true));
        assert!(!check(6, 8, true));
        assert!(!check(7, 8, true));
        assert!(check(9, 8, true));
    }

    /// 真正的 D3D 解码和视频输出，只传测试图，在播放总线上模拟设备丢失。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "需要 Windows 硬件编码器、D3D11 解码器和交互桌面"]
    async fn gpu_error_recovers_in_the_same_window() {
        use super::super::*;
        use stream_host::{CaptureConfig, CaptureSource, PipelineEvent, VideoPipelineFactory};
        use stream_proto::VideoProfile;

        let _serial = multi_session_tests::WINDOW_TESTS.lock().await;
        crate::init_gstreamer(&crate::test_plugin_dir()).unwrap();
        let window =
            WinSessionHandle::open("Video recovery", false, false, SessionStage::Ended { reason: String::new() }, None)
                .unwrap();
        let mut sink = window.attach_sink().unwrap();
        let hwnd = window.shared.hwnd() as usize;
        assert!(!window.shared.is_streaming());
        sink.check_video_health(true).unwrap();
        assert!(matches!(*window.shared.stage.lock(), SessionStage::Recovering { .. }));
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let cfg = CaptureConfig {
            source: CaptureSource::Test,
            profile: VideoProfile { height: 720, fps: 30, codec: Codec::Hevc, ..Default::default() },
            keyframe_interval_secs: 1,
            ..Default::default()
        };
        let pipe = crate::WinPipelineFactory.create(&cfg, tx).unwrap();
        let mut frame_id = 0;
        // 依次是：直接上屏、经内存中转、D3D11 输出
        for (phase, (decoder, output)) in
            [("d3d12h265dec", "d3d12videosink"), ("d3d11h265dec", "d3d12videosink"), ("d3d11h265dec", "d3d11videosink")]
                .into_iter()
                .enumerate()
        {
            let mut decoded = 0;
            let mut rendered = 0;
            let deadline = Instant::now() + Duration::from_secs(12);
            while Instant::now() < deadline && (decoded < 15 || rendered < 5) {
                let Some(event) = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await.unwrap() else {
                    panic!("test encoder stopped");
                };
                let PipelineEvent::Frame(f) = event else { panic!("{event:?}") };
                frame_id += 1;
                sink.push_encoded(&CompletedFrame {
                    frame_id,
                    capture_ts_us: f.capture_ts_us,
                    codec: cfg.profile.codec,
                    is_keyframe: f.is_keyframe,
                    payload: f.data,
                })
                .unwrap();
                decoded += sink.drain_decode_samples().len();
                sink.check_video_health(false).unwrap();
                if let Some(chain) = &sink.chain {
                    rendered = chain.vsink.property::<gst::Structure>("stats").get::<u64>("rendered").unwrap();
                }
            }
            eprintln!("playback phase={phase} decoded={decoded} rendered={rendered}");
            assert!(decoded >= 15 && rendered >= 5);
            assert!(window.shared.is_streaming());
            assert_eq!(window.shared.hwnd() as usize, hwnd);
            let chain = sink.chain.as_ref().unwrap();
            let factory = |e: &gst::Element| e.factory().unwrap().name().to_string();
            assert_eq!(factory(&chain.pipeline.by_name("decoder").unwrap()), decoder);
            assert_eq!(factory(&chain.vsink), output);
            if phase < 2 {
                let err = gst::message::Error::builder(gst::ResourceError::Failed, "DXGI_ERROR_DEVICE_REMOVED")
                    .src(&chain.vsink)
                    .build();
                chain.pipeline.bus().unwrap().post(err).unwrap();
                sink.check_video_health(false).unwrap();
                assert!(sink.chain.is_none());
                assert!(sink.take_keyframe_request());
                assert!(matches!(*window.shared.stage.lock(), SessionStage::Recovering { .. }));
                pipe.force_keyframe().unwrap();
            }
        }
        sink.finish().unwrap();
        drop(window);
    }
}
