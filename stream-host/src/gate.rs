//! 编码前的闸门：已经编码、还没发出去的数据太多，或者线路里排队太久时，先不让新画面进编码器。
//!
//! 编码后的帧互相参考，发送队列里丢一个包，后面就都解不出来，只能再发一张大关键帧，线路窄的时候
//! 越发越堵。原始画面没有这个问题：晚一点采、少采几帧，只是帧率低一些，画面不断。
//!
//! 关闸用“等”而不是“丢”：桌面不动时采集端不会再送第二次，丢掉的那帧就永远补不回来了。

use std::{
    collections::VecDeque,
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

/// 一帧最多等这么久。线路彻底断掉时也每秒放一帧，不让采集停顿检查误以为采集坏了。
const MAX_WAIT: Duration = Duration::from_secs(1);
/// 积压（节拍器加 QUIC 缓冲）按当前码率超过这么久就关闸。
const MAX_BACKLOG: Duration = Duration::from_millis(50);
/// 往返时间比平时多出这么多、而且持续了 [`RTT_PERSIST`]，说明线路里（路由器）在排队。
const RTT_EXTRA: Duration = Duration::from_millis(60);
const RTT_PERSIST: Duration = Duration::from_millis(60);
/// 排空时留一点，不等到完全排空。
const RTT_LEAVE: Duration = Duration::from_millis(30);
const DRAIN_MAX: Duration = Duration::from_millis(300);
/// 反复排空这么久，往返时间都没降下来，就把现在的往返时间当“平时”。
const FUTILE_AFTER: Duration = Duration::from_secs(3);
/// 拿最近这么久里最短的往返时间当“平时”。
const RTT_WINDOW: Duration = Duration::from_secs(10);
/// 一个报告周期里往返时间至少多出这么多（一次都没降下来），才算一直在排队。
const STANDING: Duration = Duration::from_millis(40);
const STANDING_HEAVY: Duration = Duration::from_millis(150);
const HELD: Duration = Duration::from_millis(150);
const HELD_HEAVY: Duration = Duration::from_millis(350);
/// 刚开流（或刚确认线路变远）时往返时间还没稳定，第一张关键帧也会排一阵，先不据此降码率。
const STARTUP_GRACE: Duration = Duration::from_secs(2);

#[derive(Default)]
struct GateState {
    hold: bool,
    closed: bool,
    waiting: bool,
    blocked: Duration,
}

/// 采集线程和会话之间的闸门。采集管线在画面进编码器之前调用 [`FrameGate::pass`]。
#[derive(Default)]
pub struct FrameGate {
    state: Mutex<GateState>,
    cond: Condvar,
}

impl FrameGate {
    /// 等到允许编码，返回等了多久。最多等 [`MAX_WAIT`]。
    pub fn pass(&self) -> Duration {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !s.hold || s.closed {
            return Duration::ZERO;
        }
        let start = Instant::now();
        s.waiting = true;
        while s.hold && !s.closed {
            let Some(left) = MAX_WAIT.checked_sub(start.elapsed()).filter(|d| !d.is_zero()) else { break };
            s = self.cond.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        s.waiting = false;
        let waited = start.elapsed();
        s.blocked += waited;
        waited
    }

    /// 停止管线前必须调用：放走正在等的画面，之后不再拦。
    pub fn close(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        self.cond.notify_all();
    }

    /// 开闸或关闸，返回现在是否有画面在等。
    pub(crate) fn set_hold(&self, hold: bool) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.hold != hold {
            s.hold = hold;
            if !hold {
                self.cond.notify_all();
            }
        }
        hold && s.waiting && !s.closed
    }

    /// 从上次调用到现在，画面一共等了多久（写日志用）。
    pub(crate) fn take_blocked(&self) -> Duration {
        std::mem::take(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()).blocked)
    }
}

/// 一个接收报告周期里的排队情况。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QueueSignal {
    /// 有画面等着、QUIC 却发不动的时间
    pub held: Duration,
    /// 整个周期里往返时间最少多出多少
    pub standing: Duration,
    /// 排队期间交给发送队列的速率，和收到的速率一比就知道是不是我们自己塞满的
    pub offered_kbps: u32,
    /// 连着两个报告都在排队，不是一张大帧造成的
    pub sustained: bool,
}

/// 根据积压和往返时间决定要不要关闸，并给码率控制攒一份排队情况。
pub(crate) struct QueueMonitor {
    started: Instant,
    /// 往返时间的滑动最小值（单调队列）
    rtts: VecDeque<(Instant, Duration)>,
    above_since: Option<Instant>,
    hold_until: Instant,
    check_after: Instant,
    held: Duration,
    /// 为了排空线路停下来的时间，不确定排队的是不是我们
    drained: Duration,
    standing: Option<Duration>,
    queued_reports: u32,
    offered_peak: u32,
    /// 排空时往返时间确实降了，说明排队的是我们自己的数据
    drain_works: bool,
    /// 正在看这次排空有没有用：看到什么时候、停之前往返时间多出多少
    trial: Option<(Instant, Duration)>,
    /// 现在的码率
    kbps: u32,
    /// 从什么时候开始排空、当时多出来多少往返时间；有效果就重新记
    drained_from: Option<(Instant, Duration)>,
}

impl QueueMonitor {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            started: now,
            rtts: VecDeque::new(),
            above_since: None,
            hold_until: now,
            check_after: now,
            held: Duration::ZERO,
            drained: Duration::ZERO,
            standing: None,
            queued_reports: 0,
            offered_peak: 0,
            drain_works: false,
            trial: None,
            kbps: 0,
            drained_from: None,
        }
    }

    /// 重新开流、换管线：之前的排队不算数。往返时间的基线留着，线路没变。
    pub(crate) fn restart(&mut self, now: Instant) {
        let rtts = std::mem::take(&mut self.rtts);
        *self = Self { rtts, ..Self::new(now) };
    }

    /// `pacer` 和 `quic` 是两处正在排队的字节数。返回要不要关闸。
    pub(crate) fn update(&mut self, now: Instant, pacer: u64, quic: u64, kbps: u32, rtt: Duration) -> bool {
        self.kbps = kbps;
        let queue_ms = |bytes: u64| bytes * 8 / u64::from(kbps.max(crate::rate::MIN_BITRATE_KBPS));
        while self.rtts.back().is_some_and(|&(_, r)| r >= rtt) {
            self.rtts.pop_back();
        }
        self.rtts.push_back((now, rtt));
        while self.rtts.front().is_some_and(|&(at, _)| now.saturating_duration_since(at) > RTT_WINDOW) {
            self.rtts.pop_front();
        }
        let base = self.rtts.front().map_or(rtt, |&(_, r)| r);
        let extra = rtt.saturating_sub(base);
        self.standing = Some(self.standing.map_or(extra, |s| s.min(extra)));

        // 往返时间自己也会晃，降到一半以下才算是停下来的功劳
        if let Some((until, before)) = self.trial {
            if extra * 2 <= before {
                self.drain_works = true;
            }
            if now > until || self.drain_works {
                self.trial = None;
            }
        }

        // 长距离线路的往返时间本来就晃得更大
        if extra <= RTT_EXTRA + base / 4 {
            self.above_since = None;
            self.drained_from = None;
        } else {
            let since = *self.above_since.get_or_insert(now);
            if now >= self.check_after && now.saturating_duration_since(since) >= RTT_PERSIST {
                let (from, before) = *self.drained_from.get_or_insert((now, extra));
                if extra * 10 < before * 8 {
                    self.drained_from = Some((now, extra));
                } else if now.saturating_duration_since(from) >= FUTILE_AFTER {
                    // 停了好几次往返时间也不降：排队的不是我们，或者线路换了一条更远的路。按现在的水平重新算
                    self.rtts.clear();
                    self.rtts.push_back((now, rtt));
                    self.standing = None;
                    self.above_since = None;
                    self.drained_from = None;
                    self.drain_works = false;
                    // 和刚开流一样，QUIC 要重新适应一阵才发得开
                    self.started = now;
                    return queue_ms(pacer + quic) > MAX_BACKLOG.as_millis() as u64;
                }
                self.hold_until = now + (extra - RTT_LEAVE).min(DRAIN_MAX);
                // 停下来的效果要过一个往返才看得到，这之前不重复判断
                self.check_after = self.hold_until + base + RTT_PERSIST;
                self.trial = Some((self.check_after, extra));
            }
        }
        queue_ms(pacer + quic) > MAX_BACKLOG.as_millis() as u64 || now < self.hold_until
    }

    /// 上一次 [`Self::update`] 之后，画面一直在等的时间。`link_busy` 是 QUIC 自己也有数据发不出去：
    /// 只有节拍器在排队，是我们自己摊得慢，不能说明线路窄。
    pub(crate) fn note_waiting(&mut self, now: Instant, elapsed: Duration, link_busy: bool) {
        if link_busy {
            self.held += elapsed;
        } else if now < self.hold_until {
            self.drained += elapsed;
        }
    }

    /// 收到一次接收报告。持续排队、该降码率时返回这段时间的情况。
    pub(crate) fn on_report(&mut self, now: Instant, offered_kbps: u32, rx_kbps: u32) -> Option<QueueSignal> {
        // 光是往返时间变长，也可能是线路换了一条更远的路。发得比收得多，或者停一下就能降下来，才是我们在排队
        let ours = self.drain_works
            || f64::from(offered_kbps) > f64::from(rx_kbps) * 1.15 + f64::from(self.kbps) * 0.05;
        let drained = std::mem::take(&mut self.drained);
        let held = std::mem::take(&mut self.held) + if ours { drained } else { Duration::ZERO };
        let standing = self.standing.take().filter(|_| ours).unwrap_or_default();
        if now.saturating_duration_since(self.started) < STARTUP_GRACE || (held <= HELD && standing <= STANDING) {
            self.queued_reports = 0;
            self.offered_peak = 0;
            self.drain_works = false;
            return None;
        }
        self.queued_reports += 1;
        self.offered_peak = self.offered_peak.max(offered_kbps);
        (self.queued_reports >= 2 || held > HELD_HEAVY || standing > STANDING_HEAVY)
            .then_some(QueueSignal { held, standing, offered_kbps: self.offered_peak, sustained: self.queued_reports >= 2 })
    }
}

/// 我们一直在发、对方却完全没有回音，持续这么久才算线路断过。
const SILENT: Duration = Duration::from_millis(400);
/// 断过之后这么久内收到的报告，统计的还是中断期间的丢包和排队。
const AFTER_INTERRUPTION: Duration = Duration::from_secs(1);

/// 分辨线路是断了一下还是带宽不够：带宽不够时对方的确认包一直在来，断线时什么都收不到。
#[derive(Default)]
pub(crate) struct InterruptionWatch {
    rx: u64,
    tx: u64,
    /// 从什么时候开始发出去的包没有回音
    silent_since: Option<Instant>,
    recovered_at: Option<Instant>,
}

impl InterruptionWatch {
    /// `rx`、`tx` 是连接累计收发的 UDP 包数。线路刚恢复时返回中断了多久。
    pub(crate) fn update(&mut self, now: Instant, rx: u64, tx: u64, rtt: Duration) -> Option<Duration> {
        let (heard, sent) = (rx != self.rx, tx != self.tx);
        (self.rx, self.tx) = (rx, tx);
        if !heard {
            if sent {
                self.silent_since.get_or_insert(now);
            }
            return None;
        }
        let silent = now.saturating_duration_since(self.silent_since.take()?);
        // 远距离线路本来就要等一个往返才有回音
        if silent < SILENT.max(rtt * 3) {
            return None;
        }
        self.recovered_at = Some(now);
        Some(silent)
    }

    pub(crate) fn just_recovered(&self, now: Instant) -> bool {
        self.recovered_at.is_some_and(|at| now.saturating_duration_since(at) < AFTER_INTERRUPTION)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn only_silence_while_sending_counts_as_an_interruption() {
        let t = Instant::now();
        let rtt = 40 * MS;
        let mut w = InterruptionWatch::default();
        // 正常收发，再加上双方都没数据的一段静止桌面
        for i in 1..10u64 {
            assert_eq!(w.update(t + 100 * MS * i as u32, i, i * 10, rtt), None);
        }
        assert_eq!(w.update(t + 5000 * MS, 9, 90, rtt), None);
        assert_eq!(w.update(t + 5100 * MS, 9, 100, rtt), None);
        assert_eq!(w.update(t + 5200 * MS, 10, 110, rtt), None);
        assert!(!w.just_recovered(t + 5200 * MS));
        // 一直在发，一秒没有回音
        for i in 0..10u64 {
            assert_eq!(w.update(t + 5300 * MS + 100 * MS * i as u32, 10, 120 + i, rtt), None);
        }
        assert_eq!(w.update(t + 6300 * MS, 11, 130, rtt), Some(1000 * MS));
        assert!(w.just_recovered(t + 6800 * MS));
        assert!(!w.just_recovered(t + 7400 * MS));
    }

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn closing_the_gate_releases_a_waiting_frame() {
        let gate = Arc::new(FrameGate::default());
        assert_eq!(gate.pass(), Duration::ZERO);
        for close in [false, true] {
            gate.set_hold(true);
            let g = gate.clone();
            let waiter = std::thread::spawn(move || g.pass());
            while !gate.set_hold(true) {
                std::thread::sleep(MS);
            }
            if close { gate.close() } else { gate.set_hold(false); }
            assert!(waiter.join().unwrap() < MAX_WAIT);
        }
        // 关掉之后不再拦，停管线时不会卡住
        gate.set_hold(true);
        assert_eq!(gate.pass(), Duration::ZERO);
    }

    #[test]
    fn a_frame_never_waits_longer_than_the_limit() {
        let gate = FrameGate::default();
        gate.set_hold(true);
        let waited = gate.pass();
        assert!(waited >= MAX_WAIT && waited < MAX_WAIT * 2, "{waited:?}");
        assert_eq!(gate.take_blocked(), waited);
        assert_eq!(gate.take_blocked(), Duration::ZERO);
    }

    #[test]
    fn holds_on_backlog_and_reopens_once_drained() {
        let now = Instant::now();
        let mut m = QueueMonitor::new(now);
        // 10 Mbps 下 50 ms 是 62.5 KB，两处合起来算
        assert!(!m.update(now, 30_000, 30_000, 10_000, 20 * MS));
        assert!(m.update(now, 40_000, 30_000, 10_000, 20 * MS));
        assert!(!m.update(now, 0, 30_000, 10_000, 20 * MS));
    }

    #[test]
    fn only_a_persistent_rtt_rise_drains_the_link() {
        let mut now = Instant::now();
        let mut m = QueueMonitor::new(now);
        let mut step = |m: &mut QueueMonitor, rtt: Duration| {
            now += 10 * MS;
            m.update(now, 0, 0, 10_000, rtt)
        };
        for _ in 0..20 {
            assert!(!step(&mut m, 20 * MS));
        }
        // 尖峰只有一下
        for _ in 0..4 {
            assert!(!step(&mut m, 200 * MS));
        }
        assert!(!step(&mut m, 25 * MS));
        // 一直高：关闸排空，然后放开看效果，不会一直关着
        let held = (0..60).filter(|_| step(&mut m, 200 * MS)).count();
        assert!((10..50).contains(&held), "{held}");
        // 怎么停都降不下来，说明不是我们在排队，之后就不再停了
        for _ in 0..400 {
            step(&mut m, 200 * MS);
        }
        assert!((0..100).all(|_| !step(&mut m, 200 * MS)));
    }

    #[test]
    fn one_big_frame_or_a_single_late_report_is_not_a_queue() {
        let start = Instant::now();
        let mut m = QueueMonitor::new(start);
        let report = |m: &mut QueueMonitor, at: u32, held: u32, busy: bool| {
            m.note_waiting(start + MS * at, MS * held, busy);
            m.on_report(start + MS * at, 40_000, 40_000)
        };
        // 开流头两秒不判断
        assert_eq!(report(&mut m, 1000, 400, true), None);
        assert_eq!(report(&mut m, 1500, 400, true), None);
        // 只有一次；或者只是节拍器自己摊得慢
        assert_eq!(report(&mut m, 2500, 200, true), None);
        assert_eq!(report(&mut m, 3000, 0, true), None);
        assert_eq!(report(&mut m, 3500, 400, false), None);
        assert_eq!(report(&mut m, 4000, 400, false), None);
        // 连续两次，或者一次就很严重
        assert_eq!(report(&mut m, 4500, 200, true), None);
        assert!(report(&mut m, 5000, 200, true).is_some());
        assert_eq!(report(&mut m, 5500, 0, true), None);
        assert!(report(&mut m, 6000, 400, true).is_some());
    }

    #[test]
    fn a_longer_path_with_a_wandering_rtt_is_not_a_queue() {
        let start = Instant::now();
        let mut m = QueueMonitor::new(start);
        // 之前是局域网，开流 3 秒后往返时间变成 60 ms 上下晃动，收发速率一样
        for i in 0..1000u32 {
            let now = start + MS * (10 * i);
            let rtt = if i < 300 { MS } else { MS * (52 + (i * 7) % 17) };
            m.update(now, 0, 0, 12_000, rtt);
            if i % 50 == 49 {
                assert_eq!(m.on_report(now, 11_400, 11_100), None, "{i}");
            }
        }
    }

    #[test]
    fn a_queue_that_drains_when_we_pause_is_ours() {
        let start = Instant::now();
        let mut m = QueueMonitor::new(start);
        let (mut queue_ms, mut found) = (0.0f64, false);
        // 收发速率看起来一样，但停下来队列就短，放开又涨回来
        for i in 0..1000u32 {
            let now = start + MS * (10 * i);
            let hold = m.update(now, 0, 0, 12_000, MS * (20 + queue_ms as u32));
            if i > 300 {
                queue_ms = if hold { (queue_ms - 10.0).max(45.0) } else { (queue_ms + 5.0).min(130.0) };
            }
            if i % 50 == 49 {
                found |= m.on_report(now, 11_400, 11_100).is_some();
            }
        }
        assert!(found);
    }

    #[test]
    fn standing_queue_uses_the_lowest_rtt_of_the_period() {
        let start = Instant::now();
        let mut m = QueueMonitor::new(start);
        let mut now = start + STARTUP_GRACE;
        let mut period = |m: &mut QueueMonitor, rx: u32, rtts: &[u32]| {
            for &r in rtts {
                now += 100 * MS;
                m.update(now, 0, 0, 10_000, MS * r);
            }
            m.on_report(now, 48_000, rx)
        };
        assert_eq!(period(&mut m, 10_000, &[20, 20, 20, 20]), None);
        // 晃动：周期里回到过平时的水平
        for _ in 0..4 {
            assert_eq!(period(&mut m, 10_000, &[90, 120, 25, 130]), None);
        }
        // 发多少收多少，只是变慢了：可能是线路变远，不算
        for _ in 0..3 {
            assert_eq!(period(&mut m, 47_000, &[75, 75, 75, 75]), None);
        }
        assert_eq!(period(&mut m, 10_000, &[90, 90, 90, 90]), None);
        assert_eq!(period(&mut m, 10_000, &[90, 90, 90, 90]).unwrap().standing, 70 * MS);
        m.restart(now);
        assert_eq!(m.on_report(now + STARTUP_GRACE, 0, 0), None);
        // 基线还在
        m.update(now + MS, 0, 0, 10_000, 220 * MS);
        assert_eq!(m.on_report(now + STARTUP_GRACE, 10_000, 5_000).unwrap().standing, 200 * MS);
    }
}
