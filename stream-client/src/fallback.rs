//! 线路太窄、关键帧怎么也收不齐时，临时降一档分辨率，线路恢复后再升回去。
//!
//! 关键帧有最小体积：5 Mbps 的线路看 4K，码率降到底，一张关键帧也要传一两秒，期间丢一点就得重来。
//! 只改这次会话实际用的分辨率，不改用户的设置。

use std::time::{Duration, Instant};

use stream_proto::{VideoProfile, profile::SUPPORTED_HEIGHTS};

/// 连着这么多张不同的关键帧没收齐就降一档。
const FAILED_KEYFRAMES: u32 = 2;
/// 画面至少停了这么久。
const FROZEN_FOR: Duration = Duration::from_secs(1);
/// 主机的码率已经降到档位的这个比例以下，才说明是线路窄，不是一阵丢包。
const NARROW_SHARE: f64 = 0.6;
/// 线路好了这么久才升回一档；升完又不行，等待时间翻倍。
const RESTORE_AFTER: Duration = Duration::from_secs(10);
const RESTORE_AFTER_MAX: Duration = Duration::from_secs(600);
/// 升回之后这么久没再出问题，等待时间恢复原样。
const RESTORE_PROVEN: Duration = Duration::from_secs(60);

pub(crate) struct ResolutionFallback {
    /// 用户要的高度；没在降档时为 None
    wanted: Option<u16>,
    good_since: Option<Instant>,
    restore_after: Duration,
    restored_at: Option<Instant>,
}

impl ResolutionFallback {
    pub(crate) fn new() -> Self {
        Self { wanted: None, good_since: None, restore_after: RESTORE_AFTER, restored_at: None }
    }

    /// 用户自己选了分辨率：从头来。
    pub(crate) fn reset(&mut self) {
        *self = Self::new();
    }

    /// 画面重新开始了（换了帧率、编码、屏幕等）：之前线路够用不代表现在也够，重新等。
    pub(crate) fn picture_restarted(&mut self) {
        self.good_since = None;
    }

    /// 用户要的档位（保存设置、写日志用），不受临时降档影响。
    pub(crate) fn wanted(&self, active: VideoProfile) -> VideoProfile {
        VideoProfile { height: self.wanted.unwrap_or(active.height), ..active }
    }

    /// 又要请求一张关键帧。`failed` 是连着几张只收到一部分（见 `FrameReassembler::failed_keyframes`），
    /// `frozen` 是画面停了多久，还没出过画面时从开始等算起。需要降档时返回新档位。
    pub(crate) fn keyframe_failed(
        &mut self,
        failed: u32,
        frozen: Duration,
        host_kbps: Option<u32>,
        active: VideoProfile,
        now: Instant,
    ) -> Option<VideoProfile> {
        self.good_since = None;
        let narrow = host_kbps.is_some_and(|k| f64::from(k) < f64::from(active.target_bitrate_kbps(None)) * NARROW_SHARE);
        if failed < FAILED_KEYFRAMES || frozen < FROZEN_FOR || !narrow {
            return None;
        }
        let height = SUPPORTED_HEIGHTS.iter().rev().copied().find(|&h| h < active.height)?;
        self.wanted.get_or_insert(active.height);
        if self.restored_at.take().is_some_and(|t| now.saturating_duration_since(t) < RESTORE_PROVEN) {
            self.restore_after = (self.restore_after * 2).min(RESTORE_AFTER_MAX);
        } else {
            self.restore_after = RESTORE_AFTER;
        }
        Some(VideoProfile { height, ..active })
    }

    /// 主机每半秒报一次码率。降档后的码率也用满了，说明线路至少够这一档，升回一档试试。
    pub(crate) fn on_stats(&mut self, host_kbps: u32, limited: bool, healthy: bool, active: VideoProfile, now: Instant) -> Option<VideoProfile> {
        let wanted = self.wanted?;
        if active.height >= wanted {
            self.wanted = None;
            return None;
        }
        if limited || !healthy || f64::from(host_kbps) < f64::from(active.target_bitrate_kbps(None)) * 0.95 {
            self.good_since = None;
            return None;
        }
        if now.saturating_duration_since(*self.good_since.get_or_insert(now)) < self.restore_after {
            return None;
        }
        let height = SUPPORTED_HEIGHTS.iter().copied().find(|&h| h > active.height && h <= wanted)?;
        self.good_since = None;
        self.restored_at = Some(now);
        if height == wanted {
            self.wanted = None;
        }
        Some(VideoProfile { height, ..active })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);

    fn at(height: u16) -> VideoProfile {
        VideoProfile { height, ..VideoProfile::default() }
    }

    #[test]
    fn lowers_only_when_keyframes_keep_failing_on_a_narrow_link() {
        let now = Instant::now();
        let mut f = ResolutionFallback::new();
        let p = at(2160);
        // 断网什么都没收到，或者一直是同一张没收齐
        assert_eq!(f.keyframe_failed(0, SEC * 5, Some(3_000), p, now), None);
        assert_eq!(f.keyframe_failed(1, SEC * 5, Some(3_000), p, now), None);
        // 码率没降下来：只是一阵丢包
        assert_eq!(f.keyframe_failed(3, SEC, Some(p.target_bitrate_kbps(None)), p, now), None);
        assert_eq!(f.keyframe_failed(3, SEC / 2, Some(3_000), p, now), None);
        assert_eq!(f.keyframe_failed(2, SEC * 2, Some(3_000), p, now), Some(at(1440)));
        // 设置里仍是用户要的
        assert_eq!(f.wanted(at(1440)), p);
        // 降完还不行就继续降，降到最低为止
        assert_eq!(f.keyframe_failed(2, SEC * 3, Some(3_000), at(1440), now), Some(at(1080)));
        assert_eq!(f.keyframe_failed(9, SEC * 3, Some(1_500), at(720), now), None);
    }

    #[test]
    fn restores_step_by_step_and_waits_longer_after_a_failed_try() {
        let mut now = Instant::now();
        let mut f = ResolutionFallback::new();
        let lower = |f: &mut ResolutionFallback, from: u16, now| {
            f.keyframe_failed(FAILED_KEYFRAMES, SEC * 2, Some(3_000), at(from), now).unwrap()
        };
        lower(&mut f, 2160, now);
        lower(&mut f, 1440, now);
        let full = |h: u16| at(h).target_bitrate_kbps(None);
        // 码率还没回满、或主机说带不动，都不升
        let mut wait = |f: &mut ResolutionFallback, h: u16, kbps: u32, limited: bool, secs: u32| {
            (0..secs * 2).find_map(|_| {
                now += SEC / 2;
                f.on_stats(kbps, limited, true, at(h), now).map(|p| (p.height, now))
            })
        };
        assert!(wait(&mut f, 1080, 3_000, false, 60).is_none());
        assert!(wait(&mut f, 1080, full(1080), true, 60).is_none());
        assert_eq!(wait(&mut f, 1080, full(1080), false, 12).unwrap().0, 1440);
        let (h, t) = wait(&mut f, 1440, full(1440), false, 12).unwrap();
        assert_eq!(h, 2160);
        assert_eq!(f.wanted(at(2160)), at(2160));
        // 刚升回来又不行：下次等得更久
        lower(&mut f, 2160, t + SEC);
        assert!(wait(&mut f, 1440, full(1440), false, 15).is_none());
        assert_eq!(wait(&mut f, 1440, full(1440), false, 10).unwrap().0, 2160);
        f.reset();
        assert!(wait(&mut f, 1440, full(1440), false, 30).is_none());
    }
}
