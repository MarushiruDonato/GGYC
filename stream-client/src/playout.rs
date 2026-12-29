//! 播放缓冲：均衡、流畅两种延迟模式下，每帧不是收齐就显示，而是按“主机采集时刻 + 固定延迟”准点显示。
//!
//! 网络一抖，帧到得忽早忽晚，收齐就显示的话画面一顿一顿的。这里给每帧算一个显示时刻：
//! `采集时刻 + 最近 10 秒里最快的那一帧的传输时间 + 缓冲 D`。到得快的帧等一等，
//! 慢了不超过 D 的帧照样准点，慢得更多的到了就立刻显示（不丢）。
//!
//! 缓冲 D 跟着线路抖动自动调：取最近 10 秒传输时间超出最快那帧的第 95 百分位，再加 8 ms 余量，
//! 限制在模式的范围里。往上调得快（每帧最多 +4 ms），往下调得慢（每秒最多 −2 ms），
//! 免得画面忽快忽慢。
//!
//! 补发：缓冲多长，控制端就能多等多久补发的包（见 session 里的 `jitter_timeout`），
//! 少了包的帧更多能补齐，请求关键帧、冻屏都少了。补发要一个往返才到，流畅模式在丢包的线路上
//! 至少缓冲这么久，否则往返时间一长，补回来的帧总是错过显示时刻。只按第 95 百分位算发现不了：
//! 丢包不重时，等补发的帧不到 5%。

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use stream_proto::LatencyMode;

/// 算传输时间分布用最近这么久的帧。
const WINDOW: Duration = Duration::from_secs(10);
/// 缓冲比测出的抖动多留这么多。
const MARGIN_MS: f64 = 8.0;
/// 缓冲每帧最多加这么多。
const STEP_UP_MS: f64 = 4.0;
/// 缓冲每秒最多减这么多。
const STEP_DOWN_MS: f64 = 2.0;

/// 流畅模式等一次补发：缓冲比往返时间多留这么多，用来发现缺包、排队和重发。
const REPAIR_MARGIN_MS: f64 = 40.0;
/// 为了等补发，缓冲最多加到这么长。
pub(crate) const REPAIR_MAX_MS: f64 = 450.0;
/// 最近 [`WINDOW`] 里丢包到了这个比例才等补发。不丢包时多等没有好处。
const LOSSY: f64 = 0.003;

/// 各模式缓冲的（最小、最大、起始）毫秒数；低延迟模式不缓冲。
fn bounds(mode: LatencyMode) -> Option<(f64, f64, f64)> {
    match mode {
        LatencyMode::LowLatency => None,
        LatencyMode::Balanced => Some((20.0, 50.0, 30.0)),
        LatencyMode::Smooth => Some((50.0, 150.0, 80.0)),
    }
}

pub struct PlayoutClock {
    mode: LatencyMode,
    /// (收齐时刻, 传输时间 ms)
    samples: VecDeque<(Instant, f64)>,
    scratch: Vec<f64>,
    delay_ms: f64,
    last_step_down: Instant,
    last_due: Option<Instant>,
    /// 平滑过的往返时间
    rtt_ms: Option<f64>,
    /// (时刻, 累计收到的包, 累计丢的包)
    packets: VecDeque<(Instant, u64, u64)>,
}

impl PlayoutClock {
    pub fn new(mode: LatencyMode) -> Self {
        let mut clock = Self {
            mode,
            samples: VecDeque::new(),
            scratch: Vec::new(),
            delay_ms: 0.0,
            last_step_down: Instant::now(),
            last_due: None,
            rtt_ms: None,
            packets: VecDeque::new(),
        };
        clock.set_mode(mode);
        clock
    }

    pub fn mode(&self) -> LatencyMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: LatencyMode) {
        self.mode = mode;
        self.delay_ms = bounds(mode).map_or(0.0, |(_, _, start)| start);
        self.last_step_down = Instant::now();
    }

    pub fn on_rtt(&mut self, rtt_ms: f64) {
        self.rtt_ms = Some(self.rtt_ms.map_or(rtt_ms, |old| old * 0.9 + rtt_ms * 0.1));
    }

    /// 定期报告会话开始以来收到、丢了多少个包（补发之前的丢包）。
    pub fn on_packets(&mut self, now: Instant, received: u64, lost: u64) {
        self.packets.push_back((now, received, lost));
        while self.packets.front().is_some_and(|(at, ..)| now.saturating_duration_since(*at) > WINDOW) {
            self.packets.pop_front();
        }
    }

    /// 等一次补发要多长的缓冲；线路没怎么丢包时为 None。
    fn repair_ms(&self) -> Option<f64> {
        let (&(_, r0, l0), &(_, r1, l1)) = (self.packets.front()?, self.packets.back()?);
        // 晚到的包会从丢包数里扣掉，累计值可能变小
        let (received, lost) = (r1.saturating_sub(r0) as f64, l1.saturating_sub(l0) as f64);
        (lost > 0.0 && lost >= (received + lost) * LOSSY)
            .then_some((self.rtt_ms? + REPAIR_MARGIN_MS).min(REPAIR_MAX_MS))
    }

    /// 现在的缓冲；低延迟模式为 None。
    pub fn delay(&self) -> Option<Duration> {
        bounds(self.mode).map(|_| Duration::from_secs_f64(self.delay_ms / 1000.0))
    }

    /// 一帧在 `now` 收齐、从主机采集到现在用了 `transit_ms`（时钟还没对上时为 None）：
    /// 返回它该在什么时刻送去解码显示。低延迟模式返回 None（马上送）。
    ///
    /// 返回的时刻不早于上一帧的：帧必须按顺序解码。
    pub fn schedule(&mut self, now: Instant, transit_ms: Option<f64>) -> Option<Instant> {
        let (mut min, mut max, _) = bounds(self.mode)?;
        if self.mode == LatencyMode::Smooth
            && let Some(repair) = self.repair_ms()
        {
            min = min.max(repair);
            max = max.max(repair);
        }
        let mut due = now;
        if let Some(t) = transit_ms {
            self.samples.push_back((now, t));
            while self.samples.front().is_some_and(|(at, _)| now.saturating_duration_since(*at) > WINDOW) {
                self.samples.pop_front();
            }
            let base = self.samples.iter().map(|(_, t)| *t).fold(f64::INFINITY, f64::min);
            self.scratch.clear();
            self.scratch.extend(self.samples.iter().map(|(_, t)| t - base));
            let index = self.scratch.len() * 95 / 100;
            let p95 = *self.scratch.select_nth_unstable_by(index, f64::total_cmp).1;
            let target = (p95 + MARGIN_MS).clamp(min, max);
            if target > self.delay_ms {
                self.delay_ms = (self.delay_ms + STEP_UP_MS).min(target);
            } else if now.saturating_duration_since(self.last_step_down) >= Duration::from_secs(1) {
                self.delay_ms = (self.delay_ms - STEP_DOWN_MS).max(target);
                self.last_step_down = now;
            }
            let hold_ms = base + self.delay_ms - t;
            if hold_ms > 0.0 {
                due = now + Duration::from_secs_f64(hold_ms / 1000.0);
            }
        }
        if let Some(last) = self.last_due
            && due < last
        {
            due = last;
        }
        self.last_due = Some(due);
        Some(due)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    #[test]
    fn low_latency_does_not_hold_frames() {
        let mut p = PlayoutClock::new(LatencyMode::LowLatency);
        assert_eq!(p.schedule(Instant::now(), Some(20.0)), None);
        assert_eq!(p.delay(), None);
    }

    #[test]
    fn jittery_arrivals_are_shown_on_an_even_cadence() {
        let mut p = PlayoutClock::new(LatencyMode::Smooth);
        let start = Instant::now();
        // 60 帧：采集间隔 16.67 ms，传输时间在 10～40 ms 之间乱跳
        let jitter = [0.0, 30.0, 5.0, 25.0, 12.0, 0.0, 28.0, 8.0];
        let mut dues = Vec::new();
        for i in 0..240u64 {
            let capture = start + Duration::from_micros(i * 16_667);
            let transit = 10.0 + jitter[i as usize % jitter.len()];
            let arrival = capture + Duration::from_secs_f64(transit / 1000.0);
            dues.push(p.schedule(arrival, Some(transit)).unwrap());
        }
        // 后一半显示间隔都是 16.67 ms 左右；缓冲每秒缩 2 ms，那一帧早 2 ms
        for w in dues[120..].windows(2) {
            let gap = w[1].saturating_duration_since(w[0]).as_secs_f64() * 1000.0;
            assert!((gap - 16.67).abs() < 2.5, "gap {gap:.2} ms");
        }
        // 缓冲盖住了 30 ms 的抖动，但不会无谓地拉长
        let d = p.delay().unwrap();
        assert!(d >= ms(38) && d <= ms(80), "{d:?}");
    }

    #[test]
    fn a_frame_later_than_the_buffer_is_shown_at_once_and_order_is_kept() {
        let mut p = PlayoutClock::new(LatencyMode::Balanced);
        let start = Instant::now();
        let a = p.schedule(start, Some(10.0)).unwrap();
        // 下一帧晚了 200 ms：马上显示，不早于上一帧
        let later = start + ms(216);
        let b = p.schedule(later, Some(210.0)).unwrap();
        assert_eq!(b, later.max(a));
    }

    /// 每 500 毫秒收 500 个包、丢 `lost` 个，帧都准时到，跑 `secs` 秒后的缓冲（毫秒）。
    fn settled(mode: LatencyMode, rtt_ms: f64, lost: u64, secs: u64) -> u128 {
        let mut p = PlayoutClock::new(mode);
        let start = Instant::now();
        p.on_rtt(rtt_ms);
        for i in 0..secs * 60 {
            let now = start + Duration::from_micros(i * 16_667);
            if i % 30 == 0 {
                p.on_packets(now, i / 30 * 500, i / 30 * lost);
            }
            p.schedule(now, Some(10.0));
        }
        p.delay().unwrap().as_millis()
    }

    #[test]
    fn smooth_mode_waits_for_one_retransmission_only_on_lossy_links() {
        use LatencyMode::{Balanced, Smooth};
        // 丢 1%：够等一个往返；往返很长时有上限，很短时仍用原来的下限
        assert_eq!(settled(Smooth, 200.0, 5, 30), 240);
        assert_eq!(settled(Smooth, 900.0, 5, 30), 450);
        assert_eq!(settled(Smooth, 5.0, 5, 30), 50);
        // 不丢包、丢得很少、均衡模式都不加
        assert_eq!(settled(Smooth, 200.0, 0, 30), 50);
        assert_eq!(settled(Smooth, 200.0, 1, 30), 50);
        assert_eq!(settled(Balanced, 200.0, 5, 30), 20);
    }

    #[test]
    fn buffer_comes_back_after_the_link_stops_losing() {
        let mut p = PlayoutClock::new(LatencyMode::Smooth);
        let start = Instant::now();
        p.on_rtt(200.0);
        let mut run = |from: u64, to: u64| {
            for i in from * 60..to * 60 {
                let now = start + Duration::from_micros(i * 16_667);
                if i % 30 == 0 {
                    p.on_packets(now, i / 30 * 500, (i / 30).min(20) * 5);
                }
                p.schedule(now, Some(10.0));
            }
            p.delay().unwrap()
        };
        assert_eq!(run(0, 10), ms(240));
        // 丢包停了，等最近 10 秒的丢包率降下来才开始往回退，每秒 2 毫秒
        assert_eq!(run(10, 16), ms(240));
        assert!(run(16, 130) <= ms(50));
    }

    #[test]
    fn buffer_shrinks_slowly_once_the_link_calms_down() {
        let mut p = PlayoutClock::new(LatencyMode::Smooth);
        let start = Instant::now();
        let mut now = start;
        // 先抖 10 秒，缓冲涨上去
        for i in 0..600u64 {
            let t = if i % 3 == 0 { 120.0 } else { 10.0 };
            p.schedule(now, Some(t));
            now += Duration::from_micros(16_667);
        }
        let high = p.delay().unwrap();
        assert!(high >= ms(110), "{high:?}");
        // 之后很稳：抖动的样本 10 秒后才出窗口，之后每秒最多降 2 ms（15 秒里最多降 5 秒的量）
        for _ in 0..(60 * 15) {
            p.schedule(now, Some(10.0));
            now += Duration::from_micros(16_667);
        }
        let after = p.delay().unwrap();
        assert!(after < high && high - after <= ms(12), "{high:?} -> {after:?}");
    }
}
