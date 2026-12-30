//! 按线路情况决定每帧带多少冗余包。
//!
//! 只用于控制端能解整帧冗余的会话。丢包越多带得越多；测出线路容量后退回默认冗余量，
//! 因为那时的丢包多半是塞满造成的，多发只会更堵。码率降下来以后还一直在丢，说明不是带宽问题，再恢复。

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use stream_proto::{LatencyMode, fec::FecPlan};

/// 包太少的报告算不出可靠的丢包率。
const MIN_PACKETS: u32 = 20;
/// 丢包率变大马上跟上，变小时每过这么久减半：下一阵丢包来之前不要急着撤掉冗余。
const LOSS_HALF_LIFE: Duration = Duration::from_secs(8);
/// 丢包率低于各档上限时，每这么多个数据包配一个冗余包；更高时用 [`HEAVY_GROUP`]。
const GROUPS: [(f64, u8); 2] = [(0.01, 5), (0.04, 3)];
const HEAVY_GROUP: u8 = 2;
/// 流畅模式在最近 [`AVERAGE_OVER`] 的平均丢包率到这么多时才多带冗余。
/// 不看 [`RecentLoss`]：它记的是峰值，平均丢 1% 的线路来一小阵丢包就会超过。
const SMOOTH_FROM: f64 = 0.03;
const AVERAGE_OVER: Duration = Duration::from_secs(10);
/// 丢包率低于这个值算干净线路，用默认冗余量。
pub(crate) const CLEAN: f64 = 0.003;
/// 丢包率到这么多，声音重复发两份，低一些时发一份。一阵丢包常有几十毫秒，只多一份还会一起丢：
/// 按模拟网络的 5% 丢包算，不重复缺 5.2%，一份缺 1.2%，两份缺 0.4%。
const AUDIO_TWO_COPIES: f64 = 0.015;
/// 测出容量后，头两个报告里还有降码率之前发的包，不看。
const SETTLE_REPORTS: u32 = 2;
/// 之后看最近这么多个报告，至少 [`MIN_JUDGED`] 个里有四分之三还在丢包，就恢复冗余。
const JUDGED_REPORTS: usize = 8;
const MIN_JUDGED: usize = 6;
const STILL_LOSING: f64 = 0.02;

/// 最近的丢包率：变大马上跟上，变小慢慢降。
#[derive(Debug, Default)]
pub(crate) struct RecentLoss(Option<(Instant, f64)>);

impl RecentLoss {
    pub fn get(&self, now: Instant) -> f64 {
        self.0.map_or(0.0, |(at, loss)| {
            loss * 0.5f64.powf(now.saturating_duration_since(at).as_secs_f64() / LOSS_HALF_LIFE.as_secs_f64())
        })
    }

    pub fn note(&mut self, now: Instant, loss: f64) {
        self.0 = Some((now, loss.max(self.get(now))));
    }
}

#[derive(Debug, Default)]
enum Capacity {
    /// 没测出线路容量，冗余按丢包率给
    #[default]
    Unknown,
    /// 测出了容量，只用默认冗余量。记着之后的报告里哪些还在丢包
    Limited { skipped: u32, losing: VecDeque<bool> },
    /// 降了码率照样丢，不是带宽问题，冗余照给，直到这次测出的容量作废。
    /// 之后又因塞满降码率时也不撤：实测撤了更卡，码率自己会降到连冗余一起装得下
    NotTheCause,
}

#[derive(Debug, Default)]
pub(crate) struct Redundancy {
    loss: RecentLoss,
    /// 最近的报告：(时刻, 收到的包, 丢的包)
    reports: VecDeque<(Instant, u32, u32)>,
    capacity: Capacity,
}

impl Redundancy {
    /// 处理一次接收报告。`lost` 不含主机自己的发送队列丢掉的包，
    /// `limited` 表示码率控制器现在有没有测出的线路容量。
    pub fn on_report(&mut self, now: Instant, received: u32, lost: u32, limited: bool) {
        let total = received.saturating_add(lost);
        let reliable = total >= MIN_PACKETS;
        let loss = f64::from(lost) / f64::from(total.max(1));
        if reliable {
            self.loss.note(now, loss);
            self.reports.push_back((now, received, lost));
            while self.reports.front().is_some_and(|(at, ..)| now.saturating_duration_since(*at) > AVERAGE_OVER) {
                self.reports.pop_front();
            }
        }
        self.note_capacity(limited, reliable.then_some(loss));
    }

    /// 线路刚断过：这份报告里的丢包说明不了平时的丢包率，只更新容量状态。
    pub fn on_interruption(&mut self, limited: bool) {
        self.note_capacity(limited, None);
    }

    fn note_capacity(&mut self, limited: bool, loss: Option<f64>) {
        if !limited {
            self.capacity = Capacity::Unknown;
            return;
        }
        if matches!(self.capacity, Capacity::Unknown) {
            self.capacity = Capacity::Limited { skipped: 0, losing: VecDeque::new() };
        }
        let (Capacity::Limited { skipped, losing }, Some(loss)) = (&mut self.capacity, loss) else { return };
        if *skipped < SETTLE_REPORTS {
            *skipped += 1;
            return;
        }
        if losing.len() == JUDGED_REPORTS {
            losing.pop_front();
        }
        losing.push_back(loss >= STILL_LOSING);
        if losing.len() >= MIN_JUDGED && losing.iter().filter(|&&l| l).count() * 4 >= losing.len() * 3 {
            self.capacity = Capacity::NotTheCause;
        }
    }

    fn average_loss(&self, now: Instant) -> f64 {
        // 画面静止时没有新报告，旧的不会被挤掉，这里也要按时间筛
        let (received, lost) = self
            .reports
            .iter()
            .filter(|(at, ..)| now.saturating_duration_since(*at) <= AVERAGE_OVER)
            .fold((0.0, 0.0), |(r, l), (_, received, lost)| (r + f64::from(*received), l + f64::from(*lost)));
        lost / f64::max(received + lost, 1.0)
    }

    /// 下一帧的冗余。`whole_frame` 是控制端能不能解整帧冗余。
    pub fn plan(&self, now: Instant, is_keyframe: bool, whole_frame: bool, mode: LatencyMode) -> FecPlan {
        let standard = FecPlan::standard(is_keyframe, whole_frame);
        // 分组异或加密分组收效有限；关键帧默认就带得多
        if !whole_frame || is_keyframe || matches!(self.capacity, Capacity::Limited { .. }) {
            return standard;
        }
        let loss = self.loss.get(now);
        // 流畅模式的播放缓冲等得到补发，丢包不重时多带只是多花流量；丢得多了，补发的包也会丢
        if loss < CLEAN || (mode == LatencyMode::Smooth && self.average_loss(now) < SMOOTH_FROM) {
            return standard;
        }
        let group_size = GROUPS.iter().find(|(below, _)| loss < *below).map_or(HEAVY_GROUP, |(_, group)| *group);
        FecPlan { group_size, whole_frame }
    }

    /// 每个声音包另外重复发几份。每份连包头约 0.18 Mbps，线路塞满时最多一份。
    pub fn audio_copies(&self, now: Instant) -> u32 {
        match self.loss.get(now) {
            loss if loss < CLEAN => 0,
            loss if loss < AUDIO_TWO_COPIES || matches!(self.capacity, Capacity::Limited { .. }) => 1,
            _ => 2,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 控制端能解整帧冗余时，低延迟模式下普通帧的分组大小。
    fn group(r: &Redundancy, now: Instant) -> u8 {
        r.plan(now, false, true, LatencyMode::LowLatency).group_size
    }

    /// 1000 个包里丢 `lost` 个的报告。
    fn report(r: &mut Redundancy, now: Instant, lost: u32, limited: bool) {
        r.on_report(now, 1_000 - lost, lost, limited);
    }

    #[test]
    fn group_size_follows_the_loss_rate() {
        let now = Instant::now();
        for (lost, size) in [(0, 16), (2, 16), (3, 5), (9, 5), (10, 3), (39, 3), (40, 2), (300, 2)] {
            let mut r = Redundancy::default();
            report(&mut r, now, lost, false);
            assert_eq!(r.plan(now, false, true, LatencyMode::LowLatency), FecPlan { group_size: size, whole_frame: true }, "{lost}");
        }
    }

    #[test]
    fn audio_is_repeated_only_on_lossy_links() {
        let now = Instant::now();
        for (lost, limited, copies) in [(0, false, 0), (2, false, 0), (5, false, 1), (50, false, 2), (50, true, 1), (0, true, 0)] {
            let mut r = Redundancy::default();
            report(&mut r, now, lost, limited);
            assert_eq!(r.audio_copies(now), copies, "{lost} {limited}");
        }
    }

    #[test]
    fn loss_rate_rises_at_once_and_halves_every_eight_seconds() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut r = Redundancy::default();
        report(&mut r, start, 60, false);
        // 紧接着的干净报告不会马上撤掉冗余
        report(&mut r, start, 0, false);
        assert_eq!([0, 8, 24, 40].map(|s| group(&r, at(s))), [2, 3, 5, 16]);
        report(&mut r, at(40), 60, false);
        assert_eq!(group(&r, at(40)), 2);
    }

    #[test]
    fn keyframes_and_old_controllers_get_the_standard_plan() {
        let now = Instant::now();
        let mut r = Redundancy::default();
        report(&mut r, now, 100, false);
        for (keyframe, whole, mode) in [
            (true, true, LatencyMode::LowLatency),
            (false, false, LatencyMode::LowLatency),
            (true, false, LatencyMode::Balanced),
        ] {
            assert_eq!(r.plan(now, keyframe, whole, mode), FecPlan::standard(keyframe, whole), "{keyframe} {whole} {mode:?}");
        }
        assert_eq!(r.plan(now, false, true, LatencyMode::Balanced).group_size, 2);
    }

    #[test]
    fn smooth_mode_adds_redundancy_only_on_heavy_loss() {
        let now = Instant::now();
        for (lost, size) in [(0, 16), (29, 16), (30, 3), (40, 2)] {
            let mut r = Redundancy::default();
            report(&mut r, now, lost, false);
            assert_eq!(r.plan(now, false, true, LatencyMode::Smooth).group_size, size, "{lost}");
        }
        // 平均丢 1%、中间有一小阵丢 5%：不加
        let mut r = Redundancy::default();
        for i in 0..20 {
            report(&mut r, now + Duration::from_millis(i * 500), if i % 5 == 4 { 50 } else { 0 }, false);
        }
        let end = now + Duration::from_millis(9500);
        assert_eq!(r.plan(end, false, true, LatencyMode::Smooth).group_size, 16);
        assert_eq!(r.plan(end, false, true, LatencyMode::Balanced).group_size, 2);
        // 画面静止后没有新报告，10 秒前的丢包不再算数
        let mut r = Redundancy::default();
        report(&mut r, now, 50, false);
        for (secs, size) in [(10, 3), (11, 16)] {
            assert_eq!(r.plan(now + Duration::from_secs(secs), false, true, LatencyMode::Smooth).group_size, size, "{secs}");
        }
    }

    #[test]
    fn tiny_reports_and_interruptions_do_not_change_the_loss_rate() {
        let now = Instant::now();
        let mut r = Redundancy::default();
        r.on_report(now, 0, 19, false);
        r.on_interruption(false);
        assert_eq!(group(&r, now), 16);
        r.on_report(now, 0, 20, false);
        assert_eq!(group(&r, now), 2);
    }

    #[test]
    fn measured_capacity_falls_back_until_loss_proves_it_is_not_the_cause() {
        let now = Instant::now();
        let mut r = Redundancy::default();
        report(&mut r, now, 50, false);
        assert_eq!(group(&r, now), 2);
        // 跳过 2 个，再攒够 6 个还在丢包的报告；太小的报告和断线不算数
        for i in 0..7 {
            report(&mut r, now, 50, true);
            r.on_report(now, 0, 19, true);
            r.on_interruption(true);
            assert_eq!(group(&r, now), 16, "{i}");
        }
        report(&mut r, now, 50, true);
        assert_eq!(group(&r, now), 2);
        // 恢复以后不再看丢包情况，直到容量作废
        for _ in 0..10 {
            report(&mut r, now, 0, true);
        }
        assert_eq!(group(&r, now), 2);
        report(&mut r, now, 0, false);
        report(&mut r, now, 50, true);
        assert_eq!(group(&r, now), 16);
    }

    #[test]
    fn stays_standard_when_loss_stops_after_the_rate_cut() {
        let now = Instant::now();
        let mut r = Redundancy::default();
        // 降码率之前发的包还在丢的两个报告不看
        report(&mut r, now, 100, true);
        report(&mut r, now, 100, true);
        for _ in 0..30 {
            report(&mut r, now, 0, true);
            assert_eq!(group(&r, now), 16);
        }
        // 容量作废后重新按丢包率给
        report(&mut r, now, 0, false);
        assert_eq!(group(&r, now), 2);
    }

    #[test]
    fn three_quarters_of_the_recent_reports_must_still_lose() {
        let now = Instant::now();
        for (lossy_in_four, restored) in [(2, false), (3, true)] {
            let mut r = Redundancy::default();
            for _ in 0..SETTLE_REPORTS {
                report(&mut r, now, 0, true);
            }
            for i in 0..40 {
                report(&mut r, now, if i % 4 < lossy_in_four { 20 } else { 0 }, true);
            }
            assert_eq!(group(&r, now) != 16, restored, "{lossy_in_four}");
        }
    }
}
