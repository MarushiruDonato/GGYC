use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Timing {
    pub(super) playout: Duration,
    pub(super) offset_ms: i32,
}

impl Timing {
    /// 抖动缓冲会跟随画面延迟。手动正偏移只追加一次，负偏移由 video_due 处理。
    pub(super) fn audio_extra(&self) -> Duration {
        Duration::from_millis(self.offset_ms.max(0) as u64)
    }

    pub(super) fn video_due(
        &self,
        now: Instant,
        due: Option<Instant>,
        previous: Option<Instant>,
    ) -> Instant {
        let extra = Duration::from_millis(self.offset_ms.saturating_neg().max(0) as u64);
        (due.unwrap_or(now) + extra).max(previous.unwrap_or(now))
    }
}

pub(super) fn cursor_source_width(width: u32, scale_percent: u32) -> i32 {
    (u64::from(width) * 100 / u64::from(scale_percent.max(1))).clamp(1, i32::MAX as u64) as i32
}

/// 最多排队等显示的帧数：装得下 144 帧/秒时最长的有意延迟（450 ms 缓冲加 300 ms 手动延后）。
const MAX_SCHEDULED: usize = 128;

/// 播放等待队列和解码器各自维护丢帧状态。关键帧刚排队时，解码器还没有收到它。
#[derive(Default)]
pub(super) struct ScheduleGate {
    waiting_for_keyframe: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ScheduleDecision {
    Keep,
    Drop,
    ClearAndRequest,
    ReplaceWithKeyframe,
}

impl ScheduleGate {
    pub(super) fn decide(
        &mut self,
        count: usize,
        bytes: usize,
        size: usize,
        keyframe: bool,
    ) -> ScheduleDecision {
        const MAX_BYTES: usize = 48 * 1024 * 1024;
        if count >= MAX_SCHEDULED || bytes.saturating_add(size) > MAX_BYTES {
            self.waiting_for_keyframe = !keyframe || size > MAX_BYTES;
            return if self.waiting_for_keyframe {
                ScheduleDecision::ClearAndRequest
            } else {
                ScheduleDecision::ReplaceWithKeyframe
            };
        }
        if self.waiting_for_keyframe && !keyframe {
            return ScheduleDecision::Drop;
        }
        self.waiting_for_keyframe = false;
        ScheduleDecision::Keep
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_delay_adds_only_positive_offset() {
        let mut timing = Timing {
            playout: Duration::from_millis(80),
            offset_ms: 15,
        };
        let now = Instant::now();
        assert_eq!(timing.audio_extra(), Duration::from_millis(15));
        assert_eq!(timing.video_due(now, None, None), now);
        timing.offset_ms = -200;
        assert_eq!(timing.audio_extra(), Duration::ZERO);
        assert_eq!(
            timing.video_due(now, Some(now + timing.playout), None),
            now + Duration::from_millis(280)
        );
    }

    #[test]
    fn offset_changes_do_not_reorder_frames() {
        let now = Instant::now();
        let prev = now + Duration::from_millis(100);
        assert_eq!(Timing::default().video_due(now, None, Some(prev)), prev);
    }

    #[test]
    fn cursor_width_cannot_round_to_zero_or_overflow() {
        assert_eq!(cursor_source_width(1, 300), 1);
        assert_eq!(cursor_source_width(1920, 150), 1280);
        assert_eq!(cursor_source_width(u32::MAX, 0), i32::MAX);
    }

    #[test]
    fn lost_scheduled_frames_require_a_keyframe_even_at_zero_delay() {
        let mut gate = ScheduleGate::default();
        assert_eq!(
            gate.decide(MAX_SCHEDULED, 0, 1, false),
            ScheduleDecision::ClearAndRequest
        );
        assert_eq!(gate.decide(0, 0, 1, false), ScheduleDecision::Drop);
        assert_eq!(gate.decide(0, 0, 1, true), ScheduleDecision::Keep);
        assert_eq!(gate.decide(0, 0, 1, false), ScheduleDecision::Keep);
        assert_eq!(
            gate.decide(1, 48 * 1024 * 1024, 1, true),
            ScheduleDecision::ReplaceWithKeyframe
        );
        assert_eq!(
            gate.decide(0, 0, usize::MAX, true),
            ScheduleDecision::ClearAndRequest
        );
    }
}
