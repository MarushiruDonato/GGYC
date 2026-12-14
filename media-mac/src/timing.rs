use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Timing {
    pub(super) playout: Duration,
    pub(super) offset_ms: i32,
}

impl Timing {
    pub(super) fn audio_delay_ns(&self) -> i64 {
        let delay = self
            .playout
            .saturating_add(Duration::from_millis(self.offset_ms.max(0) as u64));
        delay.as_nanos().min(i64::MAX as u128) as i64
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
        if count >= 96 || bytes.saturating_add(size) > MAX_BYTES {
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
        assert_eq!(timing.audio_delay_ns(), 95_000_000);
        assert_eq!(timing.video_due(now, None, None), now);
        timing.offset_ms = -200;
        assert_eq!(timing.audio_delay_ns(), 80_000_000);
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
            gate.decide(96, 0, 1, false),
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
