//! 传文件时给远程画面让路的拥塞控制。
//!
//! 平时就是 BBR，能跑多快跑多快。有画面在传时改用另一套窗口：盯着往返时间，一有数据开始排队就收，
//! 让路由器的队列一直是空的，画面用剩下的才归文件。画面自己报告丢包时再收一次，
//! 这样 Wi-Fi 这类两个方向互相影响的线路也能顾到。
//!
//! 有的线路限速时不排队，超过就丢，延迟看不出变化，只能靠丢包判断。丢得多时，能到多少就是线路能过多少，
//! 直接按它收。画面从本机发出时不用等丢包：窗口算的是两者合计，画面正在发多少，文件就少发多少。
//!
//! 放在拥塞控制这一层而不是应用层，是因为 QUIC 按窗口平滑发包，应用层只能整块放行，每块都是一次突发。

use std::{
    any::Any,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU8, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use quinn::congestion::{BbrConfig, Controller, ControllerFactory, ControllerMetrics};
use quinn_proto::RttEstimator;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// 不限速
    #[default]
    Free,
    /// 有画面在传，给它让路
    Yield,
    /// 正在网络测试，先停下
    Hold,
}

/// 允许自己造成的排队时间。
const TARGET: Duration = Duration::from_millis(8);
/// 多久调一次窗口。抖动一阵一阵的，每阵十几毫秒，这么长时间里总有几个包没赶上。
const STEP: Duration = Duration::from_millis(50);
/// 每隔这么久停一下，把队列放空，重新量一次空闲时的往返时间。
const DRAIN_EVERY: Duration = Duration::from_secs(10);
/// 因为丢包减速后，过这么久开始看效果。
const TRIAL_SETTLE: Duration = Duration::from_millis(100);
/// 看多久下结论：自己的丢包随时知道，画面的要等对方报告。
const TRIAL: Duration = Duration::from_millis(400);
const TRIAL_VIDEO: Duration = Duration::from_millis(1200);
/// 画面每半秒报告一次。减速后这么久之内到的报告，说的还是减速前的情况。
const STALE_REPORT: Duration = Duration::from_millis(700);
/// 丢到这个程度一定是超过了线路，不会是线路自己的毛病。
const OVERLOAD: f64 = 0.1;
/// 线路自己的丢包率最多认这么高。
const MAX_NOISE: f64 = 0.03;
/// 因为丢包知道了线路的上限后，这段时间里只用到它的九成，不去反复碰。
const LIMIT_HOLD: Duration = Duration::from_secs(15);
const LIMIT_SHARE: f64 = 0.9;
/// 没碰到上限也丢包，说明是零星丢包，多久之内不再凭它推断上限。
const LIMIT_DOUBT: Duration = Duration::from_secs(60);
/// 确认画面丢包和文件无关后，多久不再理会。
const DEAF: Duration = Duration::from_secs(10);
/// 窗口下限。一次只发一两个包时，对方会攒 25 毫秒左右才确认，看起来就像在排队。
const MIN_PACKETS: f64 = 4.0;
/// 只因为延迟减速、或者给画面让出时，至少留着这条连接跑过的最高速度的这么多。
const KEEP_SHARE: f64 = 0.1;
/// 往返时间一直明显偏高，持续这么久就停一下重新量。
const REMEASURE_AFTER: Duration = Duration::from_millis(400);
/// 丢到这个程度算丢了很多。
const SWAMPED_LOSS: f64 = 0.2;
/// 丢了很多包之后，这么久内都让 BBR 按实际情况收窗口。
const SWAMPED_HOLD: Duration = Duration::from_secs(5);
/// BBR 每 10 秒自己也会收窄窗口量一次，占这么久再加一个往返，不能当成窗口卡住。
const BBR_PROBE: Duration = Duration::from_millis(200);
/// 量过之后至少隔这么久再量：每次量都要停发两个往返。
const REMEASURE_EVERY: Duration = Duration::from_secs(10);

static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);
/// 画面最近一次报告丢包的时间，从 [`STARTED`] 起的毫秒数，0 是还没有过。
static TROUBLE: AtomicU64 = AtomicU64::new(0);

/// 本机一共发出了多少字节的画面。
static VIDEO_SENT: AtomicU64 = AtomicU64::new(0);

/// 发送画面的数据时调用，本机正在让路的文件传输马上让出这么多。
pub fn note_video_sent(bytes: usize) {
    VIDEO_SENT.fetch_add(bytes as u64, Relaxed);
}

/// 每次统计画面收包时调用，看画面的和被看的一方各自报。丢得明显时，本机正在让路的文件传输马上减速。
pub fn note_video_loss(received: u64, lost: u64) {
    if lost >= 3 && lost * 100 > received + lost {
        TROUBLE.store(STARTED.elapsed().as_millis() as u64 + 1, Relaxed);
    }
}

/// 调整一条连接的发送方式。连接要用 [`Factory`] 建立。
#[derive(Clone)]
pub struct Courtesy(Arc<AtomicU8>);

impl Courtesy {
    pub fn of(conn: &quinn::Connection) -> Option<Self> {
        conn.congestion_state().into_any().downcast::<Control>().ok().map(|c| Self(c.mode))
    }

    pub fn set(&self, mode: Mode) {
        self.0.store(mode as u8, Relaxed);
    }
}

pub struct Factory(Arc<BbrConfig>);

impl Factory {
    pub fn new(initial_window: u64) -> Self {
        let mut bbr = BbrConfig::default();
        bbr.initial_window(initial_window);
        Self(Arc::new(bbr))
    }
}

impl ControllerFactory for Factory {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Control {
            bbr: self.0.clone().build(now, current_mtu),
            config: self.0.clone(),
            mode: Arc::default(),
            mtu: f64::from(current_mtu),
            polite: None,
            peak: 0.0,
            recent: 0.0,
            idle_rtt: Duration::MAX,
            smooth_rtt: Duration::ZERO,
            bucket_lost: 0.0,
            swamped_at: None,
            longer: LongerPath::new(now),
            video: VideoRate::new(now, VIDEO_SENT.load(Relaxed)),
            bucket: (now, 0.0),
        })
    }
}

struct Control {
    /// 让路时也一直喂给它，恢复时能接着用
    bbr: Box<dyn Controller>,
    config: Arc<BbrConfig>,
    mode: Arc<AtomicU8>,
    mtu: f64,
    /// 只在让路时有
    polite: Option<Polite>,
    /// 这条连接跑过的最高速度，字节每秒
    peak: f64,
    /// 最近半秒的速度，空闲过就是 0
    recent: f64,
    /// 最短的往返时间
    idle_rtt: Duration,
    /// 现在的往返时间，平滑过
    smooth_rtt: Duration,
    /// 正在统计的这一小段里丢了多少字节，和最近一次丢得很多的时间
    bucket_lost: f64,
    swamped_at: Option<Instant>,
    longer: LongerPath,
    video: VideoRate,
    /// 正在统计的这一小段：开始时间和确认的字节
    bucket: (Instant, f64),
}

impl Control {
    fn mode(&self) -> Mode {
        match self.mode.load(Relaxed) {
            m if m == Mode::Yield as u8 => Mode::Yield,
            m if m == Mode::Hold as u8 => Mode::Hold,
            _ => Mode::Free,
        }
    }

    /// 实际只用到窗口的一小部分。画面一帧一帧地发，某一刻缓冲里还有数据，不等于线路被用满。
    ///
    /// BBR 以为用满了的话，每 10 秒会把窗口收到几个包，停几百毫秒去量往返时间，画面就卡一下；
    /// 而 Quinn 并不用那时量到的结果，白停一次。
    ///
    /// 刚丢了很多包时不算：线路可能突然变窄，要让 BBR 照实收窗口。
    fn barely_used(&self, now: Instant) -> bool {
        self.recent > 0.0
            && self.swamped_at.is_none_or(|at| now.duration_since(at) > SWAMPED_HOLD)
            && self.bbr.window() as f64 > self.recent * self.smooth_rtt.as_secs_f64() * 4.0
    }

    /// BBR 的窗口；线路变远后按新的往返时间补足，和 BBR 一样留两倍余量。
    fn free_window(&self) -> u64 {
        let window = self.bbr.window();
        if self.longer.draining.is_some() {
            return window.min((MIN_PACKETS * self.mtu) as u64);
        }
        let (Some(rtt), Some(bits)) = (self.longer.rtt, self.bbr.metrics().pacing_rate) else { return window };
        // 刚起步时 BBR 的速率是按最短往返时间猜的，会大出百倍，以实际跑到过的为准
        let speed = (bits as f64 / 8.0).min(self.peak.max(self.recent) * 3.0);
        window.max((speed * rtt.as_secs_f64() * 2.0) as u64)
    }

    /// BBR 的窗口约是线路容量的两倍，从容量的一半起步，正好把另一半让出来。
    ///
    /// 但它有时会涨到容量的几十倍，所以刚才一直在传的话，以实际送到的速度为准。
    fn entry_window(&self) -> f64 {
        let guess = self.bbr.window() as f64 / 4.0;
        self.delivering().map_or(guess, |bytes| guess.min(bytes * 0.6)).max(MIN_PACKETS * self.mtu)
    }

    /// 刚才每个往返实际送到多少字节。没在全速传时说明不了线路有多宽，返回 `None`。
    fn delivering(&self) -> Option<f64> {
        let bytes = self.recent * self.idle_rtt.min(Duration::from_secs(1)).as_secs_f64();
        (self.recent > self.peak * 0.5 && bytes > 8.0 * self.mtu).then_some(bytes)
    }

    fn start_yielding(&self, now: Instant) -> Polite {
        let mut polite = Polite::new(now, self.entry_window());
        if self.delivering().is_some() {
            polite.known_good = polite.window;
        }
        polite
    }
}

impl Controller for Control {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.bbr.on_sent(now, bytes, last_packet_number);
        match self.mode() {
            Mode::Free => self.polite = None,
            Mode::Yield if self.polite.is_none() => self.polite = Some(self.start_yielding(now)),
            _ => {}
        }
    }

    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, app_limited: bool, rtt: &RttEstimator) {
        self.smooth_rtt = rtt.get();
        self.bbr.on_ack(now, sent, bytes, app_limited || self.barely_used(now), rtt);
        self.idle_rtt = self.idle_rtt.min(rtt.min());
        if self.mode() == Mode::Free {
            // 窗口比正在跑的速度所需的两倍还小，才可能是它拖慢了发送。带宽骤降时窗口通常很大，
            // 那时停下来量，只会让急着发的关键帧更慢
            let roomy = self.bbr.window() as f64 >= self.recent * rtt.get().as_secs_f64() * 2.0;
            if self.longer.on_ack(now, sent, rtt.get(), rtt.min(), roomy) {
                // 之前按近路估的带宽已经偏低，像新连接一样重新起步
                self.bbr = self.config.clone().build(now, self.mtu as u16);
            }
        } else {
            // 让路时窗口本来就小，也有自己的量法
            self.longer.watch_again(now);
        }
        let took = now.duration_since(self.bucket.0);
        if took > Duration::from_millis(500) {
            // 隔了很久才来的确认不算，那是空闲过
            self.recent = if took < Duration::from_secs(1) { self.bucket.1 / took.as_secs_f64() } else { 0.0 };
            self.peak = self.peak.max(self.recent);
            self.bucket = (now, 0.0);
            self.bucket_lost = 0.0;
        }
        self.bucket.1 += bytes as f64;
        if let Some(polite) = &mut self.polite {
            polite.on_ack(now, sent, bytes);
        }
    }

    fn on_end_acks(&mut self, now: Instant, in_flight: u64, app_limited: bool, largest_packet_num_acked: Option<u64>) {
        self.bbr.on_end_acks(now, in_flight, app_limited || self.barely_used(now), largest_packet_num_acked);
        self.video.sample(now, VIDEO_SENT.load(Relaxed));
        if let Some(polite) = &mut self.polite {
            polite.reserve = self.video.per_sec() * self.idle_rtt.min(Duration::from_secs(1)).as_secs_f64();
            // 第一轮还没写入历史，直接用 base() 会把往返时间按 1 秒算。
            // 10 ms 的线路上，这会让窗口下限高出百倍，丢包时反而加速。
            let base = polite.base().min(polite.rtt);
            polite.floor = self.peak * base.min(Duration::from_secs(1)).as_secs_f64() * KEEP_SHARE;
            polite.on_end_acks(now, self.mtu, TROUBLE.load(Relaxed));
        }
    }

    fn on_congestion_event(&mut self, now: Instant, sent: Instant, is_persistent_congestion: bool, lost_bytes: u64) {
        self.bbr.on_congestion_event(now, sent, is_persistent_congestion, lost_bytes);
        self.bucket_lost += lost_bytes as f64;
        // 按半秒的量算比例：无线网络一小串丢包不算，线路突然变窄会丢掉一大半
        if self.bucket_lost > self.bucket.1.max(self.recent * 0.5) * SWAMPED_LOSS + 10.0 * self.mtu {
            self.swamped_at = Some(now);
        }
        // QUIC 容忍乱序后，切入让路或减速前发的包可能现在才判丢。
        // BBR 照常处理，不能凭这批过期反馈认定新窗口还太大。
        if let Some(polite) = &mut self.polite && sent >= polite.last_cut {
            polite.lost += lost_bytes as f64;
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.bbr.on_mtu_update(new_mtu);
        self.mtu = f64::from(new_mtu);
    }

    fn window(&self) -> u64 {
        match self.mode() {
            Mode::Free => self.free_window(),
            Mode::Yield => self.polite.as_ref().map_or_else(|| self.entry_window(), |p| p.window(self.mtu)) as u64,
            // 不能为 0，保活包也要占窗口
            Mode::Hold => self.mtu as u64,
        }
    }

    fn metrics(&self) -> ControllerMetrics {
        self.bbr.metrics()
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Self { bbr: self.bbr.clone_box(), config: self.config.clone(), mode: self.mode.clone(), mtu: self.mtu, polite: self.polite.clone(), peak: self.peak, recent: self.recent, idle_rtt: self.idle_rtt, smooth_rtt: self.smooth_rtt, bucket_lost: self.bucket_lost, swamped_at: self.swamped_at, longer: self.longer, video: self.video, bucket: self.bucket })
    }

    fn initial_window(&self) -> u64 {
        self.bbr.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// 发现线路中途变远了。
///
/// BBR 按最短往返时间算窗口，而 Quinn 给它的是整条连接的最小值，从不过期。中途换了一条更远的路
/// （换了出口、VPN 切换节点，或者打开了模拟延迟），窗口就一直按原来的算，小到只剩几 Mbps，再也涨不回来。
///
/// 往返时间变长也可能只是自己发得太多在排队，所以先停下来放空队列再量，量到的才算数。
#[derive(Debug, Clone, Copy)]
struct LongerPath {
    /// 放空队列后量出的往返时间，比 BBR 用的长得多时才有
    rtt: Option<Duration>,
    /// 正在统计的这一段：开始时间、最短的往返时间、收到的确认数、窗口有没有宽松过
    since: Instant,
    lowest: Duration,
    acks: u32,
    roomy: bool,
    draining: Option<Draining>,
    measured_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
struct Draining {
    /// 这之后发的包，前面已经没有我们自己的包在排队
    clear_at: Instant,
    until: Instant,
    lowest: Duration,
    acks: u32,
}

impl LongerPath {
    fn new(now: Instant) -> Self {
        Self { rtt: None, since: now, lowest: Duration::MAX, acks: 0, roomy: false, draining: None, measured_at: None }
    }

    fn watch_again(&mut self, now: Instant) {
        self.draining = None;
        self.watch_since(now);
    }

    /// `smooth` 是平滑后的往返时间，`shortest` 是 BBR 用的那个最小值，`roomy` 是窗口还宽松。刚量出线路变远时返回 `true`。
    fn on_ack(&mut self, now: Instant, sent: Instant, smooth: Duration, shortest: Duration, roomy: bool) -> bool {
        if let Some(d) = &mut self.draining {
            if sent >= d.clear_at {
                d.lowest = d.lowest.min(now.duration_since(sent));
                d.acks += 1;
            }
            if d.acks < 4 && now < d.until {
                return false;
            }
            let known = self.rtt.unwrap_or(shortest);
            let farther = d.acks > 0 && d.lowest > known + known / 2;
            if d.acks > 0 {
                self.rtt = Some(d.lowest).filter(|&r| r > shortest + shortest / 2);
            }
            self.measured_at = Some(now);
            self.watch_again(now);
            return farther;
        }
        self.lowest = self.lowest.min(smooth);
        self.acks += 1;
        self.roomy |= roomy;
        if now.duration_since(self.since) < REMEASURE_AFTER.max(BBR_PROBE + 2 * smooth) || self.acks < 8 {
            return false;
        }
        // 又变近了，不用停下来量
        self.rtt = self.rtt.map(|r| r.min(self.lowest)).filter(|&r| r > shortest + shortest / 2);
        let known = self.rtt.unwrap_or(shortest);
        if !self.roomy && self.lowest > known * 2 + Duration::from_millis(10)
            && self.measured_at.is_none_or(|at| now.duration_since(at) >= REMEASURE_EVERY)
        {
            let clear_at = now + smooth;
            self.draining = Some(Draining { clear_at, until: clear_at + 2 * smooth + Duration::from_millis(100), lowest: Duration::MAX, acks: 0 });
        }
        self.watch_since(now);
        false
    }

    fn watch_since(&mut self, now: Instant) {
        (self.since, self.lowest, self.acks, self.roomy) = (now, Duration::MAX, 0, false);
    }
}

/// 画面正在以多快的速度发出。帧是一阵一阵发的，每段至少要盖住一帧。
#[derive(Debug, Clone, Copy)]
struct VideoRate {
    since: Instant,
    base: u64,
    now: f64,
    last: f64,
}

impl VideoRate {
    const SLICE: Duration = Duration::from_millis(25);

    fn new(now: Instant, sent: u64) -> Self {
        Self { since: now, base: sent, now: 0.0, last: 0.0 }
    }

    fn sample(&mut self, now: Instant, sent: u64) {
        let took = now.duration_since(self.since);
        // 一段还没结束也先算上：大帧刚开始发，文件就要让开
        self.now = sent.saturating_sub(self.base) as f64 / took.max(Self::SLICE).as_secs_f64();
        if took >= Self::SLICE {
            *self = Self { since: now, base: sent, now: 0.0, last: self.now };
        }
    }

    fn per_sec(&self) -> f64 {
        self.now.max(self.last)
    }
}

/// 让路时的窗口。每隔 [`STEP`]（线路更慢时每个往返）调一次。
///
/// 真实线路的延迟本来就忽高忽低，也会零星丢包，都和文件传多快无关。所以：
/// - 排队要连续两次都看到才算，每次只看这段时间里最快的包，抖动影响不到它；
/// - 丢包时先减速试一下，减了没有好转就说明不是文件造成的，恢复原来的速度，并记住这条线路的底噪。
#[derive(Debug, Clone)]
struct Polite {
    /// 文件和本机发出的画面合计
    window: f64,
    /// 其中画面正在用的
    reserve: f64,
    /// 因为丢包知道的线路上限，和知道的时间
    limit: Option<(f64, Instant)>,
    limit_doubted: Option<Instant>,
    /// 低于它时放心地快涨，到了以后慢慢试探
    known_good: f64,
    /// 只因为延迟时最低收到这里，由 [`Control`] 按 [`KEEP_SHARE`] 算好
    floor: f64,
    /// 空闲时的往返时间：最近一分钟的最小值，每格 10 秒
    base: [Duration; 6],
    base_since: Instant,
    /// 本轮从这时开始，这之后发的包得到确认就算一轮
    round_start: Instant,
    round_done: bool,
    /// 攒了几个往返
    rounds: u32,
    /// 这一段从这时开始
    step_start: Instant,
    rtt: Duration,
    acked: f64,
    lost: f64,
    /// 最近四分之一秒左右送到和丢掉的字节，越早的算得越少
    recent: (f64, f64),
    /// 上一段的排队时间
    queued: Duration,
    last_cut: Instant,
    /// 线路自己的丢包率
    noise: f64,
    trial: Option<Trial>,
    trouble_seen: u64,
    /// 画面的丢包和文件无关，在这之前不理它
    deaf_until: Instant,
    drain_until: Option<Instant>,
    drained_at: Instant,
}

/// 因为丢包减速后，看有没有好转。
#[derive(Debug, Clone)]
struct Trial {
    /// 减速前的窗口
    window: f64,
    since: Instant,
    /// 减速前自己的丢包率；0 表示是画面报告的
    loss: f64,
    acked: f64,
    lost: f64,
    /// 已经减了几次
    cuts: u32,
}

impl Polite {
    fn new(now: Instant, window: f64) -> Self {
        Self {
            window,
            reserve: 0.0,
            limit: None,
            limit_doubted: None,
            // 还没碰到过上限
            known_good: f64::MAX,
            floor: 0.0,
            base: [Duration::MAX; 6],
            base_since: now,
            round_start: now,
            round_done: false,
            rounds: 0,
            step_start: now,
            rtt: Duration::MAX,
            acked: 0.0,
            lost: 0.0,
            recent: (0.0, 0.0),
            queued: Duration::ZERO,
            last_cut: now,
            noise: 0.0,
            trial: None,
            trouble_seen: TROUBLE.load(Relaxed),
            deaf_until: now,
            drain_until: None,
            drained_at: now,
        }
    }

    fn window(&self, mtu: f64) -> f64 {
        let least = MIN_PACKETS * mtu;
        if self.drain_until.is_some() {
            return least;
        }
        (self.window - self.reserve).max(self.window * KEEP_SHARE).max(least)
    }

    fn base(&self) -> Duration {
        self.base.iter().min().copied().unwrap_or(Duration::MAX)
    }

    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64) {
        self.rtt = self.rtt.min(now.saturating_duration_since(sent));
        self.acked += bytes as f64;
        self.round_done |= sent >= self.round_start;
    }

    fn on_end_acks(&mut self, now: Instant, mtu: f64, trouble: u64) {
        if !std::mem::take(&mut self.round_done) {
            return;
        }
        self.round_start = now;
        self.rounds += 1;
        let took = now.duration_since(self.step_start);
        if let Some(until) = self.drain_until {
            // 放空时窗口很小，来一个往返就看一次
            self.base[0] = self.base[0].min(self.rtt);
            if now >= until {
                self.drain_until = None;
                self.drained_at = now;
                self.restart(now);
            }
            return;
        }
        if took < STEP {
            return;
        }
        let rounds = f64::from(self.rounds);
        let (rtt, acked, lost) = (self.rtt, self.acked, self.lost);
        self.restart(now);

        if now.duration_since(self.base_since) > DRAIN_EVERY {
            self.base.rotate_right(1);
            self.base[0] = Duration::MAX;
            self.base_since = now;
            // 底噪会变，慢慢忘掉
            self.noise *= 0.7;
        }
        self.base[0] = self.base[0].min(rtt);
        let base = self.base();
        let now_queued = rtt.saturating_sub(base);
        let queued = now_queued.min(std::mem::replace(&mut self.queued, now_queued));

        // 窗口真的用上了没有。没用上时，排队和画面丢包都不是文件造成的，收窗口只会让之后传得慢；
        // 也不能涨，否则源文件读得慢时会一路涨上去
        let filling = acked / rounds >= self.window(mtu) * 0.5;
        let loss = lost / (acked + lost).max(1.0);
        self.recent = (self.recent.0 * 0.8 + acked, self.recent.1 * 0.8 + lost);
        if !filling && lost == 0.0 {
            self.trouble_seen = trouble;
            self.trial = None;
            // 自己没占队列，不用放空
            self.drained_at = now;
            return;
        }
        let video_lost = trouble != self.trouble_seen;
        self.trouble_seen = trouble;
        if loss > OVERLOAD && lost > 4.0 * mtu {
            // 减速前丢的包要过一会儿才全部算进来
            if now.duration_since(self.last_cut) >= TRIAL_SETTLE || self.limit.is_none() {
                let fits = acked / rounds + self.reserve;
                self.limit = Some((fits, now));
                self.window = self.window.min(fits * 0.8).max(self.floor).max(MIN_PACKETS * mtu);
                self.known_good = self.window;
                self.last_cut = now;
                self.trial = None;
            }
            return;
        }
        if self.trial.is_some() {
            self.watch(now, video_lost && now >= self.deaf_until, acked, lost);
        } else if video_lost && now >= self.deaf_until {
            self.try_slower(now, 0.0, 0.6);
        } else if self.beyond_noise(mtu) {
            let loss = self.recent.1 / (self.recent.0 + self.recent.1);
            if self.limit.is_some_and(|(limit, _)| self.window < limit * 0.95) {
                self.limit = None;
                self.limit_doubted = Some(now);
            }
            self.try_slower(now, loss, 0.7);
        }

        if queued > TARGET {
            let fit = ((base + TARGET).as_secs_f64() / (base + queued).as_secs_f64()).max(0.7);
            let to = self.window * fit;
            if to > self.floor {
                self.known_good = to;
                self.window = to;
                self.last_cut = now;
            } else {
                self.window = self.window.min(self.floor);
            }
            // 等这次见效再看
            self.queued = Duration::ZERO;
        } else if filling && self.trial.is_none() && now_queued < TARGET {
            let room = 1.0 - now_queued.as_secs_f64() / TARGET.as_secs_f64();
            let most = match self.limit {
                Some((limit, at)) if now.duration_since(at) < LIMIT_HOLD => (limit * LIMIT_SHARE).max(self.window),
                _ => f64::MAX,
            };
            if self.window < self.known_good {
                self.window = (self.window * (1.0 + 0.25 * room)).min(self.known_good);
            } else {
                // 很久没碰到上限说明线路空出来了，越涨越快
                let since_cut = now.duration_since(self.last_cut).as_secs_f64();
                let per_second = 0.15 * (1.0 + since_cut / 2.0);
                self.window += self.window * (per_second * took.as_secs_f64()).min(0.25) * room;
                self.known_good = self.window;
            }
            self.window = self.window.min(most);
        }
        self.window = self.window.max(MIN_PACKETS * mtu);
        if now.duration_since(self.drained_at) > DRAIN_EVERY {
            self.drain_until = Some(now + 2 * rtt);
        }
    }

    fn restart(&mut self, now: Instant) {
        self.step_start = now;
        self.rounds = 0;
        self.rtt = Duration::MAX;
        self.acked = 0.0;
        self.lost = 0.0;
    }

    /// 丢的比线路自己的零星丢包明显多。包不多时，碰巧多丢几个不算。
    fn beyond_noise(&self, mtu: f64) -> bool {
        let (received, lost) = (self.recent.0 / mtu, self.recent.1 / mtu);
        let expected = (0.005 + 2.0 * self.noise) * (received + lost);
        lost > expected + 2.5 * expected.sqrt() + 2.0
    }

    /// 减到 `to` 倍，看丢包会不会好转。
    fn try_slower(&mut self, now: Instant, loss: f64, to: f64) {
        self.trial = Some(Trial { window: self.window, since: now, loss, acked: 0.0, lost: 0.0, cuts: 1 });
        self.recent = (0.0, 0.0);
        self.known_good = self.window * 0.8;
        self.window *= to;
        self.last_cut = now;
    }

    fn watch(&mut self, now: Instant, video_lost: bool, acked: f64, lost: f64) {
        let Some(trial) = &mut self.trial else { return };
        let waited = now.duration_since(trial.since);
        // 减速前发的包还在路上
        if waited < TRIAL_SETTLE {
            return;
        }
        trial.acked += acked;
        trial.lost += lost;
        let mine = trial.lost / (trial.acked + trial.lost).max(1.0);
        let relieved = if trial.loss > 0.0 {
            if waited < TRIAL {
                return;
            }
            mine < trial.loss * 0.6
        } else if video_lost && waited > STALE_REPORT {
            false
        } else if waited < TRIAL_VIDEO {
            return;
        } else {
            true
        };
        if relieved {
            if trial.loss > 0.0 && self.limit_doubted.is_none_or(|at| now.duration_since(at) > LIMIT_DOUBT) {
                self.limit = Some((trial.window, now));
            }
            self.trial = None;
        } else if trial.cuts < 2 {
            // 也可能只是减得不够
            trial.cuts += 1;
            trial.since = now;
            (trial.acked, trial.lost) = (0.0, 0.0);
            self.window *= 0.6;
            self.last_cut = now;
        } else {
            // 不是文件造成的
            self.window = trial.window;
            if trial.loss > 0.0 {
                self.noise = self.noise.max(mine).min(MAX_NOISE);
            } else {
                self.deaf_until = now + DEAF;
                // 画面本来就在丢，先给它多留一些，再慢慢涨回去
                self.window *= 0.6;
            }
            self.known_good = self.window;
            self.trial = None;
        }
    }
}

#[cfg(test)]
mod tests;
