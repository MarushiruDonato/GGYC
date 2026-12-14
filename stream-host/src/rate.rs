//! 按控制端的接收报告自动调视频码率。
//!
//! 控制端每 500 ms 报告一次收到多少视频包、按序号算出丢了多少、实际收到的速率。
//! - 丢包达到 [`CONGESTED_LOSS`]，分两种：
//!   - **持续超速**：收到的速率接近当前码率（或者丢得很多）。这时收到的速率差不多就是线路能过的量，
//!     记下来当作“线路容量”，码率降到容量的 [`CAPACITY_SHARE`]（且至少降 15%），发送节奏也不超过容量。
//!   - **突发超速**：平均速率远低于码率，丢包来自一阵一阵的大包（关键帧按很快的节奏摊开发，
//!     瞬间超过线路）。这时收到的速率不代表线路容量，只把发送节奏压慢 20%，码率小降 15%。
//!
//!   降完等 [`DECREASE_HOLD`] 再看（丢得很重时只等 [`HEAVY_DECREASE_HOLD`]）。
//! - 丢包低于 [`CLEAN_LOSS`] 持续 [`INCREASE_AFTER`]，并且画面确实用满了当前码率：往上加一档。
//!   离已知的容量还远时加 10%；接近容量时要干净 [`PROBE_AFTER`] 才加 5%，小心试探；
//!   画面基本不动时不加（没法验证线路过不过得了）。容量 [`CAPACITY_EXPIRY`] 没被验证就作废（线路可能变好了）。
//! - 介于两者之间：不动，零星丢包交给冗余包和重传；但如果是刚加完一档就开始丢，说明这一档超过了线路，
//!   退回去，[`RETRY_AFTER_REVERT`] 之后再试，连着退回一次等待时间就翻一倍（最多 [`RETRY_AFTER_REVERT_MAX`]）。
//! - 2 分钟里因为线路塞满降了 [`LIMITED_CUTS`] 次以上，或者码率一直不到档位的 60%：
//!   [`RateController::bandwidth_limited`] 为真，控制端据此提示降分辨率。
//!
//! 2026-12-10 放慢了调整节奏：原来降完 1 秒就能再降、干净 3 秒就往上加，45 Mbps 的线路上码率在
//! 31～46 Mbps 之间来回锯齿，每次往上试都丢一阵包、画面糊一下。
//!
//! 2026-12-09 加的。之前码率固定按档位走：公网一条约 45 Mbps 的线路上看 2K 画面，主机实际发出约
//! 70 Mbps（档位码率加关键帧、冗余包和重传），丢包 36%，画面 3 分钟一直是 0 帧。

use std::time::{Duration, Instant};

/// 码率最低降到这么多。
pub const MIN_BITRATE_KBPS: u32 = 1_500;
/// 一个报告周期里丢包达到这个比例，就认为线路塞满了。
pub const CONGESTED_LOSS: f64 = 0.08;
/// 丢包低于这个比例算干净。
pub const CLEAN_LOSS: f64 = 0.02;
/// 丢包达到这个比例时连重传也停掉：补发只会更堵。
pub const HEAVY_LOSS: f64 = 0.20;
/// 一个周期里包太少（画面几乎不动）时，丢包比例不可靠，不据此降码率。
const MIN_PACKETS: u32 = 30;
/// 降过一次后至少等这么久再降：让新码率生效、排着队的包发完，也不要一阵丢包就连降好几次。
const DECREASE_HOLD: Duration = Duration::from_secs(2);
/// 丢包达到 [`HEAVY_LOSS`] 时只等这么久：线路已经塞死了，等久了画面会冻住。
const HEAVY_DECREASE_HOLD: Duration = Duration::from_millis(1000);
/// 连续干净这么久才往上加一档。
const INCREASE_AFTER: Duration = Duration::from_secs(5);
/// 已经接近测出的线路容量时，要连续干净这么久才往上试探：每次试过头都会丢一阵包。
const PROBE_AFTER: Duration = Duration::from_secs(20);
/// 加一档后马上开始丢包、退回去之后，隔这么久才再试着往上加。
const RETRY_AFTER_REVERT: Duration = Duration::from_secs(30);
/// 连着退回时等待时间翻倍，最多这么久。
const RETRY_AFTER_REVERT_MAX: Duration = Duration::from_secs(240);
/// [`LIMITED_WINDOW`] 里因线路塞满降了这么多次，就算线路带不动这一档。
const LIMITED_CUTS: usize = 3;
const LIMITED_WINDOW: Duration = Duration::from_secs(120);
/// 码率一直低于档位的 [`LIMITED_SHARE`] 这么久，也算带不动。
const LIMITED_LOW_FOR: Duration = Duration::from_secs(30);
const LIMITED_SHARE: f64 = 0.6;
/// 开流、换档后这段时间里的降码率不算“反复塞满”：一开始码率从档位往下找线路容量，
/// 本来就要连降几次（10 Mbps 的线路上从 24 Mbps 开始，头 7 秒降三次）。
const LIMITED_SETTLE: Duration = Duration::from_secs(15);
/// 估出来的线路容量、压慢的发送节奏，多久没被验证就作废。
const CAPACITY_EXPIRY: Duration = Duration::from_secs(60);
/// 视频码率最多用到线路容量的这个比例：余下的留给编码器超出目标的部分（AMF 实测满画面变化时约 20%）、
/// 冗余包、包头、声音、重传和关键帧的突发。
pub use stream_proto::profile::CAPACITY_SHARE;
/// 收到的速率（含冗余包）不到码率的这个比例，就是画面没用满码率。
const BUSY_SHARE: f64 = 0.6;

/// 码率调整的结果，用于写日志。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateChange {
    /// 持续超速：按线路容量降
    Decrease,
    /// 突发超速：发送节奏压慢，码率小降
    BurstDecrease,
    Increase,
    /// 丢的包是主机自己的发送队列丢的（节奏压得太紧），网络本身没丢：放开节奏限制，码率不动
    PaceRelaxed,
}

impl RateChange {
    pub fn label(self) -> &'static str {
        match self {
            Self::Decrease => "down",
            Self::BurstDecrease => "down (bursts)",
            Self::Increase => "up",
            Self::PaceRelaxed => "kept (pacing relaxed)",
        }
    }
}

#[derive(Debug)]
pub struct RateController {
    /// 档位本来的码率，不会超过它
    ceiling: u32,
    current: u32,
    /// 最近一次持续超速时实际通过的速率
    capacity: Option<(u32, Instant)>,
    /// 突发超速时压到的发送节奏上限
    pace_limit: Option<(u32, Instant)>,
    last_decrease: Option<Instant>,
    last_change: Instant,
    clean_since: Option<Instant>,
    last_loss: f64,
    /// 最近一次往上加的时刻和加之前的码率：加完就开始丢包时退回去
    last_increase: Option<(Instant, u32)>,
    /// 退回之后这段时间里不再往上加
    no_increase_until: Option<Instant>,
    /// 连着退回了几次（往上加的一档站住了就清零）
    revert_streak: u32,
    /// 最近因为线路塞满降码率的时刻（只留 [`LIMITED_WINDOW`] 内的）
    cuts: std::collections::VecDeque<Instant>,
    /// 码率从什么时候开始一直低于档位的 [`LIMITED_SHARE`]
    low_since: Option<Instant>,
    /// 这之前的降码率不计入 `cuts`（见 [`LIMITED_SETTLE`]）
    count_cuts_from: Instant,
}

impl RateController {
    pub fn new(ceiling_kbps: u32, now: Instant) -> Self {
        Self {
            ceiling: ceiling_kbps,
            current: ceiling_kbps,
            capacity: None,
            pace_limit: None,
            last_decrease: None,
            last_change: now,
            clean_since: None,
            last_loss: 0.0,
            last_increase: None,
            no_increase_until: None,
            revert_streak: 0,
            cuts: std::collections::VecDeque::new(),
            low_since: None,
            count_cuts_from: now + LIMITED_SETTLE,
        }
    }

    /// 线路带不动当前档位：2 分钟里因为塞满降了好几次（开流后头 15 秒找容量时的不算），
    /// 或者码率长时间不到档位的 60%。
    /// 控制端据此提示用户降分辨率（降码率只能把画面压糊，降分辨率同样码率下更清楚）。
    pub fn bandwidth_limited(&self, now: Instant) -> bool {
        let recent = self.cuts.iter().filter(|&&t| now.saturating_duration_since(t) < LIMITED_WINDOW).count();
        recent >= LIMITED_CUTS || self.low_since.is_some_and(|t| now.saturating_duration_since(t) >= LIMITED_LOW_FOR)
    }

    fn note_level(&mut self, now: Instant) {
        if f64::from(self.current) < f64::from(self.ceiling) * LIMITED_SHARE {
            self.low_since.get_or_insert(now);
        } else {
            self.low_since = None;
        }
        while self.cuts.front().is_some_and(|&t| now.saturating_duration_since(t) >= LIMITED_WINDOW) {
            self.cuts.pop_front();
        }
    }

    /// 当前该用的码率（kbps）。
    pub fn current_kbps(&self) -> u32 {
        self.current
    }

    pub fn ceiling_kbps(&self) -> u32 {
        self.ceiling
    }

    /// 估出来的线路容量（kbps），没持续超速过或已作废时为 None。
    pub fn capacity_kbps(&self) -> Option<u32> {
        self.capacity.map(|(c, _)| c)
    }

    /// 最近一个周期的丢包比例。
    pub fn last_loss(&self) -> f64 {
        self.last_loss
    }

    /// 档位变了（换分辨率、帧率、画质）：上限跟着变。已知线路容量时直接从容量允许的码率开始，
    /// 不再冲一次满档位。
    pub fn set_ceiling(&mut self, ceiling_kbps: u32, now: Instant) {
        self.ceiling = ceiling_kbps;
        // 测得太久的容量不用：停流很久后线路可能已经变好了，从低码率慢慢爬回去要很久
        if self.capacity.is_some_and(|(_, at)| now.saturating_duration_since(at) >= CAPACITY_EXPIRY) {
            self.capacity = None;
        }
        if self.pace_limit.is_some_and(|(_, at)| now.saturating_duration_since(at) >= CAPACITY_EXPIRY) {
            self.pace_limit = None;
        }
        self.current = match self.capacity {
            Some((cap, _)) => share_of(cap).max(MIN_BITRATE_KBPS).min(ceiling_kbps),
            None => ceiling_kbps,
        };
        self.last_change = now;
        self.clean_since = None;
        self.last_increase = None;
        self.no_increase_until = None;
        self.revert_streak = 0;
        // 换了档位（比如刚降了分辨率）：之前的“带不动”不算数了
        self.cuts.clear();
        self.low_since = None;
        self.count_cuts_from = now + LIMITED_SETTLE;
    }

    /// 发送节奏的上限（kbps）：不能摊得比线路还快，否则关键帧的突发会被丢。
    /// 但至少是当前码率的 1.1 倍；调用方还要保证不低于实际要发的量（见 session 里的 pace_rate_limited）。
    pub fn pace_cap_kbps(&self) -> Option<u32> {
        let by_capacity = self.capacity.map(|(cap, _)| cap / 20 * 19);
        let by_bursts = self.pace_limit.map(|(p, _)| p);
        let cap = match (by_capacity, by_bursts) {
            (Some(a), Some(b)) => a.min(b),
            (a, b) => a.or(b)?,
        };
        Some(cap.max(self.current + self.current / 10))
    }

    /// 处理一次接收报告。`lost` 是控制端按序号算出的丢包（含主机自己丢的），`own_drops` 是这段时间
    /// 主机发送队列因排太久丢掉的首发包（视频包和冗余包，不含重传），`pace_kbps` 是这段时间发送节奏的上限。
    /// 码率或发送节奏变了时返回变化，新码率用 [`Self::current_kbps`] 取。
    ///
    /// 主机自己丢的包不算线路丢包：线路一窄、队列一排长，主机就丢包，要是当成线路丢包降码率，
    /// 节奏又按降完的码率卡，码率会一路被压到底。只从丢包里扣首发包：2026-12-09 第一版连重传一起扣，
    /// 重传风暴时扣完丢包是 0，把 90% 的真实丢包也盖住了。
    pub fn on_report(
        &mut self,
        now: Instant,
        received: u32,
        lost: u32,
        own_drops: u32,
        rx_kbps: u32,
        pace_kbps: u32,
    ) -> Option<RateChange> {
        let change = self.adjust(now, received, lost, own_drops, rx_kbps, pace_kbps);
        self.note_level(now);
        change
    }

    fn adjust(
        &mut self,
        now: Instant,
        received: u32,
        lost: u32,
        own_drops: u32,
        rx_kbps: u32,
        pace_kbps: u32,
    ) -> Option<RateChange> {
        let expired = |at: Instant| now.saturating_duration_since(at) >= CAPACITY_EXPIRY;
        if self.capacity.is_some_and(|(_, at)| expired(at)) {
            self.capacity = None;
        }
        if self.pace_limit.is_some_and(|(_, at)| expired(at)) {
            self.pace_limit = None;
        }
        let total = received.saturating_add(lost);
        let reliable = total >= MIN_PACKETS;
        // 两边的统计周期对不齐，扣的时候不能扣成负数
        let own_drops = own_drops.min(lost);
        let lost = lost - own_drops;
        // 线路丢包率的分母只算真正发上线路的包：主机自己丢的包根本没上网线。
        // 原来分母还含着 own_drops，自己丢 900、发出 100 里线路丢 50（真实 50%）会被算成 5%，
        // 进而当成“只是节奏太紧”清掉限速，线路越发越堵
        let on_wire = total - own_drops;
        let link_reliable = on_wire >= MIN_PACKETS;
        let loss = if on_wire > 0 { f64::from(lost) / f64::from(on_wire) } else { 0.0 };
        let hold = if loss >= HEAVY_LOSS { HEAVY_DECREASE_HOLD } else { DECREASE_HOLD };
        let own_share = if total > 0 { f64::from(own_drops) / f64::from(total) } else { 0.0 };
        if reliable && own_share >= CONGESTED_LOSS && loss < CONGESTED_LOSS {
            self.clean_since = None;
            self.last_increase = None;
            self.last_loss = loss;
            // 发送节奏被（可能已经过时的）容量估计或突发限制卡住了：放开，按码率本身的节奏发。
            // 线路真的窄的话，接下来会看到线路丢包，再重新测
            if self.capacity.is_some() || self.pace_limit.is_some() {
                self.capacity = None;
                self.pace_limit = None;
                self.last_change = now;
                return Some(RateChange::PaceRelaxed);
            }
            // 节奏没被卡还在丢：编码器出得比码率多太多，小降一档
            if self.last_decrease.is_some_and(|t| now.saturating_duration_since(t) < DECREASE_HOLD) {
                return None;
            }
            self.current = (self.current - self.current * 15 / 100).max(MIN_BITRATE_KBPS).min(self.ceiling);
            self.last_decrease = Some(now);
            self.last_change = now;
            return Some(RateChange::BurstDecrease);
        }
        // 样本不足时不能靠局部的高接收速率推断链路干净，更不能清掉重丢包保护。
        if !link_reliable {
            if loss >= CLEAN_LOSS || own_share >= CONGESTED_LOSS {
                self.clean_since = None;
                self.last_loss = self.last_loss.max(loss);
            } else if total == 0 {
                self.last_loss = 0.0;
            }
            return None;
        }
        self.last_loss = loss;
        let busy = f64::from(rx_kbps) >= f64::from(self.current) * BUSY_SHARE;
        // 收到的速率和发送节奏差不多：是主机自己摊得慢，收到的速率说明不了线路能过多少
        let pace_bound = f64::from(pace_kbps) <= f64::from(rx_kbps) * 1.15;

        if loss >= CONGESTED_LOSS {
            self.clean_since = None;
            self.last_increase = None;
            let sustained = !pace_bound && (busy || loss >= HEAVY_LOSS);
            if sustained {
                // 塞满时收到的速率就是线路能过的量
                self.capacity = Some((rx_kbps.max(MIN_BITRATE_KBPS), now));
            }
            if self.last_decrease.is_some_and(|t| now.saturating_duration_since(t) < hold) {
                return None;
            }
            let mut target = self.current - self.current * 15 / 100;
            let change = if sustained {
                target = target.min(share_of(rx_kbps));
                RateChange::Decrease
            } else {
                if !pace_bound {
                    let limit = self.pace_limit.map_or(pace_kbps, |(p, _)| p.min(pace_kbps));
                    self.pace_limit = Some((limit / 10 * 8, now));
                }
                RateChange::BurstDecrease
            };
            self.current = target.max(MIN_BITRATE_KBPS).min(self.ceiling);
            self.last_decrease = Some(now);
            self.last_change = now;
            if now >= self.count_cuts_from {
                self.cuts.push_back(now);
            }
            return Some(change);
        }
        if loss >= CLEAN_LOSS {
            self.clean_since = None;
            // 刚往上加过就开始丢：这一档超过线路了，退回去，过一阵再试
            if let Some((at, prev)) = self.last_increase
                && now.saturating_duration_since(at) < INCREASE_AFTER
            {
                self.current = prev;
                self.last_increase = None;
                // 退回也算降过一次：紧接着的报告（新码率还没生效）不要再按塞满降一次
                self.last_decrease = Some(now);
                if busy && !pace_bound {
                    self.capacity = Some((rx_kbps.max(MIN_BITRATE_KBPS), now));
                }
                self.last_change = now;
                let wait = RETRY_AFTER_REVERT.saturating_mul(1 << self.revert_streak.min(3)).min(RETRY_AFTER_REVERT_MAX);
                self.revert_streak += 1;
                self.no_increase_until = Some(now + wait);
                return Some(RateChange::Decrease);
            }
            return None;
        }

        // 干净：线路过得了比记下的容量更多，说明容量估低了
        if let Some((cap, _)) = self.capacity
            && rx_kbps > cap
        {
            self.capacity = Some((rx_kbps, now));
        }
        // 上次往上加的一档干净地站住了：连着退回的计数清零
        if self.last_increase.is_some_and(|(at, _)| now.saturating_duration_since(at) >= INCREASE_AFTER) {
            self.last_increase = None;
            self.revert_streak = 0;
        }
        let since = *self.clean_since.get_or_insert(now);
        let near_capacity = self
            .capacity
            .is_some_and(|(cap, _)| f64::from(self.current) >= f64::from(share_of(cap)) * 0.95);
        let wait = if near_capacity { PROBE_AFTER } else { INCREASE_AFTER };
        if self.current >= self.ceiling
            || !busy
            || now.saturating_duration_since(since) < wait
            || now.saturating_duration_since(self.last_change) < wait
            || self.no_increase_until.is_some_and(|t| now < t)
        {
            return None;
        }
        let step = if near_capacity { self.current * 5 / 100 } else { self.current / 10 };
        self.last_increase = Some((now, self.current));
        self.current = (self.current + step.max(100)).min(self.ceiling);
        self.last_change = now;
        Some(RateChange::Increase)
    }
}

fn share_of(kbps: u32) -> u32 {
    (f64::from(kbps) * CAPACITY_SHARE) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 模拟一条限速线路：主机按码率的 1.15 倍发（冗余包和包头），超出线路的部分丢掉。
    /// 返回 (收到的包, 丢的包, 收到的 kbps)，按每包 1200 字节算。
    fn link(send_kbps: u32, cap_kbps: u32) -> (u32, u32, u32) {
        let wire = send_kbps + send_kbps * 15 / 100;
        let through = wire.min(cap_kbps);
        // 500 ms 一个周期
        let pkts = |kbps: u32| (u64::from(kbps) * 1000 / 8 / 1200 / 2) as u32;
        let sent = pkts(wire);
        let got = pkts(through);
        (got, sent - got, through)
    }

    const PACE: u32 = 60_000;

    #[test]
    fn settles_below_link_capacity_and_stays_there() {
        let start = Instant::now();
        let mut rc = RateController::new(72_000, start);
        let cap = 45_000;
        let mut lossy_reports = 0;
        for i in 0..240 {
            // 两分钟
            let now = start + Duration::from_millis(500 * i);
            let (got, lost, rx) = link(rc.current_kbps(), cap);
            if lost * 100 / (got + lost) >= 8 {
                lossy_reports += 1;
            }
            rc.on_report(now, got, lost, 0, rx, PACE);
        }
        // 只在开头塞一下，之后贴着线路容量走（码率×1.15 约等于 45）
        assert!(lossy_reports <= 4, "lossy reports {lossy_reports}");
        assert!(rc.current_kbps() <= 40_500, "settled at {} kbps", rc.current_kbps());
        assert!(rc.current_kbps() >= 33_000, "too conservative: {} kbps", rc.current_kbps());
        // 发送节奏不超过线路
        assert!(rc.pace_cap_kbps().unwrap() <= 45_000);
    }

    #[test]
    fn recovers_to_ceiling_when_link_gets_better() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        let mut now = start;
        for _ in 0..20 {
            let (got, lost, rx) = link(rc.current_kbps(), 10_000);
            rc.on_report(now, got, lost, 0, rx, PACE);
            now += Duration::from_millis(500);
        }
        assert!(rc.current_kbps() < 10_000);
        // 限速解除：几分钟内回到档位码率
        for _ in 0..600 {
            let (got, lost, rx) = link(rc.current_kbps(), 1_000_000);
            rc.on_report(now, got, lost, 0, rx, PACE);
            now += Duration::from_millis(500);
        }
        assert_eq!(rc.current_kbps(), 24_000);
    }

    #[test]
    fn does_not_climb_while_the_picture_is_idle() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        rc.on_report(start, 600, 400, 0, 16_000, PACE);
        let low = rc.current_kbps();
        // 画面不动：每周期只有 1 Mbps 左右，加了也验证不了线路
        for i in 1..120 {
            rc.on_report(start + Duration::from_millis(500 * i), 60, 0, 0, 1_000, PACE);
        }
        assert_eq!(rc.current_kbps(), low);
    }

    #[test]
    fn ignores_loss_when_there_is_hardly_any_traffic() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        // 画面静止：每周期只有几个包，丢一个就是 20%
        assert_eq!(rc.on_report(start, 4, 1, 0, 50, PACE), None);
        assert_eq!(rc.current_kbps(), 24_000);
    }

    #[test]
    fn small_loss_holds_and_heavy_loss_drops_quickly() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        // 5% 丢包：不动
        for i in 0..20 {
            rc.on_report(start + Duration::from_millis(500 * i), 950, 50, 0, 20_000, PACE);
        }
        assert_eq!(rc.current_kbps(), 24_000);
        // 40% 丢包：一次降到线路容量的 70%
        let now = start + Duration::from_secs(20);
        assert_eq!(rc.on_report(now, 600, 400, 0, 16_000, PACE), Some(RateChange::Decrease));
        assert_eq!(rc.current_kbps(), 11_200);
        // 1 秒内不再降
        assert_eq!(rc.on_report(now + Duration::from_millis(500), 600, 400, 0, 12_000, PACE), None);
        assert_eq!(
            rc.on_report(now + Duration::from_millis(1000), 600, 400, 0, 12_000, PACE),
            Some(RateChange::Decrease)
        );
        assert_eq!(rc.current_kbps(), 8_400);
    }

    #[test]
    fn loss_behind_our_own_pacing_is_not_a_link_measurement() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        // 主机自己只按 21 Mbps 发，收到 20 Mbps：线路有多宽不知道，不能记成容量
        assert_eq!(rc.on_report(start, 900, 100, 0, 20_000, 21_000), Some(RateChange::BurstDecrease));
        assert_eq!(rc.capacity_kbps(), None);
        assert_eq!(rc.pace_cap_kbps(), None);
    }

    #[test]
    fn burst_loss_slows_pacing_instead_of_trusting_the_average() {
        let start = Instant::now();
        let mut rc = RateController::new(40_000, start);
        // 平均只有 20 Mbps、丢 13%：是关键帧那一阵冲过了线路，不是线路只有 20 Mbps
        assert_eq!(rc.on_report(start, 1000, 150, 0, 20_000, 56_000), Some(RateChange::BurstDecrease));
        assert_eq!(rc.current_kbps(), 34_000);
        assert_eq!(rc.capacity_kbps(), None);
        assert_eq!(rc.pace_cap_kbps(), Some(44_800));
        // 再来一次：节奏再压 20%，但不低于码率的 1.1 倍
        let later = start + Duration::from_secs(2);
        assert_eq!(rc.on_report(later, 1000, 150, 0, 20_000, 44_800), Some(RateChange::BurstDecrease));
        assert_eq!(rc.pace_cap_kbps(), Some(35_840));
    }

    #[test]
    fn profile_change_starts_from_known_capacity() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        rc.on_report(start, 600, 400, 0, 20_000, PACE);
        rc.set_ceiling(72_000, start + Duration::from_secs(1));
        assert_eq!(rc.current_kbps(), 14_000);
        rc.set_ceiling(6_000, start + Duration::from_secs(2));
        assert_eq!(rc.current_kbps(), 6_000);
    }

    #[test]
    fn never_below_floor() {
        let start = Instant::now();
        let mut rc = RateController::new(6_000, start);
        for i in 0..50 {
            rc.on_report(start + Duration::from_secs(i), 500, 500, 0, 100, PACE);
        }
        assert_eq!(rc.current_kbps(), MIN_BITRATE_KBPS);
    }

    #[test]
    fn own_queue_drops_relax_pacing_instead_of_lowering_bitrate() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        // 先测出一个容量，节奏被卡在它上面
        rc.on_report(start, 600, 400, 0, 16_000, PACE);
        let kbps = rc.current_kbps();
        assert!(rc.pace_cap_kbps().is_some());
        // 之后的丢包全是主机自己队列里丢的：放开节奏，码率不动
        let later = start + Duration::from_secs(2);
        assert_eq!(rc.on_report(later, 900, 100, 100, 12_000, 12_000), Some(RateChange::PaceRelaxed));
        assert_eq!(rc.current_kbps(), kbps);
        assert_eq!(rc.pace_cap_kbps(), None);
    }

    #[test]
    fn own_drops_do_not_hide_real_link_loss() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        // 丢了 400 个，其中只有 50 个是主机自己丢的：线路照样塞满了
        assert_eq!(rc.on_report(start, 600, 400, 50, 16_000, PACE), Some(RateChange::Decrease));
        assert!(rc.current_kbps() < 24_000);
    }

    #[test]
    fn heavy_own_drops_do_not_dilute_link_loss() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        // 先测出一个容量，节奏被卡在它上面
        rc.on_report(start, 600, 400, 0, 16_000, PACE);
        assert!(rc.capacity_kbps().is_some());
        // 这一周期主机自己丢了 900 个，真正发上线路的 100 个里又丢了 50 个（线路丢包 50%）。
        // 以前分母含着自己丢的包，算成 5%，清掉限速（PaceRelaxed）
        let later = start + Duration::from_secs(2);
        let change = rc.on_report(later, 50, 950, 900, 2_000, 12_000);
        assert_ne!(change, Some(RateChange::PaceRelaxed));
        assert!(rc.pace_cap_kbps().is_some(), "pacing limit was cleared");
        assert!((rc.last_loss() - 0.5).abs() < 1e-9, "link loss {}", rc.last_loss());
        assert!(matches!(change, Some(RateChange::Decrease | RateChange::BurstDecrease)), "{change:?}");
    }

    #[test]
    fn stale_capacity_is_not_used_for_a_new_stream() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        rc.on_report(start, 600, 400, 0, 10_000, PACE);
        // 停流两分钟后重新开流：那时测的容量已经作废，从档位码率开始
        rc.set_ceiling(24_000, start + Duration::from_secs(120));
        assert_eq!(rc.current_kbps(), 24_000);
        assert_eq!(rc.capacity_kbps(), None);
    }

    #[test]
    fn does_not_keep_sawing_up_and_down_on_a_steady_link() {
        let start = Instant::now();
        let mut rc = RateController::new(72_000, start);
        let mut changes = 0;
        // 五分钟，线路一直 45 Mbps
        for i in 0..600 {
            let now = start + Duration::from_millis(500 * i);
            let (got, lost, rx) = link(rc.current_kbps(), 45_000);
            if rc.on_report(now, got, lost, 0, rx, PACE).is_some() && i >= 60 {
                changes += 1;
            }
        }
        // 头 30 秒找到位置之后，平均一分钟最多动两三次
        assert!(changes <= 10, "{changes} changes after settling");
    }

    #[test]
    fn repeated_reverts_back_off() {
        let start = Instant::now();
        let mut rc = RateController::new(40_000, start);
        let mut reverts = Vec::new();
        // 先塞一次，测出容量 30 Mbps，码率落到 21 Mbps
        rc.on_report(start, 600, 400, 0, 30_000, PACE);
        assert_eq!(rc.current_kbps(), 21_000);
        let mut prev = rc.current_kbps();
        // 之后每次往上试都开始少量丢包、退回
        for i in 1..1200 {
            let now = start + Duration::from_millis(500 * i);
            let cur = rc.current_kbps();
            let (got, lost, rx) = if cur > 21_000 { (950, 50, 30_000) } else { (1000, 0, cur) };
            rc.on_report(now, got, lost, 0, rx, PACE);
            if rc.current_kbps() < prev && cur > 21_000 {
                reverts.push(now - start);
            }
            prev = rc.current_kbps();
        }
        assert!(reverts.len() >= 3, "{reverts:?}");
        // 两次退回之间越隔越久
        let gaps: Vec<_> = reverts.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps.windows(2).all(|g| g[1] >= g[0]), "{gaps:?}");
    }

    #[test]
    fn reports_when_the_link_cannot_carry_the_profile() {
        let start = Instant::now();
        let mut rc = RateController::new(72_000, start);
        let mut now = start;
        for _ in 0..80 {
            let (got, lost, rx) = link(rc.current_kbps(), 20_000);
            rc.on_report(now, got, lost, 0, rx, PACE);
            now += Duration::from_millis(500);
        }
        assert!(rc.bandwidth_limited(now));
        // 降了档位之后重新算
        rc.set_ceiling(16_000, now);
        assert!(!rc.bandwidth_limited(now));
    }

    #[test]
    fn finding_the_link_at_start_is_not_repeated_congestion() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        // 头几秒连降三次找到 20 Mbps 左右，之后稳住
        let mut now = start;
        for _ in 0..20 {
            let (got, lost, rx) = link(rc.current_kbps(), 20_000);
            rc.on_report(now, got, lost, 0, rx, PACE);
            now += Duration::from_millis(500);
        }
        assert!(!rc.bandwidth_limited(now));
        // 稳了之后又反复塞满：算
        for i in 0..3 {
            let at = now + Duration::from_secs(10 * (i + 1));
            rc.on_report(at, 600, 400, 0, rc.current_kbps(), PACE);
        }
        assert!(rc.bandwidth_limited(now + Duration::from_secs(30)));
    }

    #[test]
    fn a_roomy_link_is_not_reported_as_limited() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        let mut now = start;
        for _ in 0..240 {
            let (got, lost, rx) = link(rc.current_kbps(), 45_000);
            rc.on_report(now, got, lost, 0, rx, PACE);
            now += Duration::from_millis(500);
        }
        assert!(!rc.bandwidth_limited(now));
        assert_eq!(rc.current_kbps(), 24_000);
    }

    #[test]
    fn tiny_on_wire_sample_cannot_trigger_increase() {
        let t = Instant::now();
        let mut r = RateController::new(12_000, t);
        r.current = 6_000;
        r.clean_since = Some(t);
        r.on_report(t + Duration::from_secs(25), 10, 1000, 990, 6000, 18000);
        assert!(r.current_kbps() <= 6000);
        assert!(r.clean_since.is_none());
        assert!(r.last_loss() >= HEAVY_LOSS);
        r.no_increase_until = Some(t + Duration::from_secs(240));
        r.set_ceiling(9000, t);
        assert!(r.no_increase_until.is_none());
    }

}
