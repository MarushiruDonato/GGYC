//! 按控制端的接收报告自动调视频码率。
//!
//! 控制端每 500 ms 报告一次收到多少视频包、按序号算出丢了多少、实际收到的速率。
//! - 丢包达到 [`CONGESTED_LOSS`]，分两种：
//!   - **持续超速**：收到的速率接近当前码率，或重丢包时计入缺口后仍有足够的负载。这时收到的速率差不多就是线路能过的量，
//!     记下来当作“线路容量”，码率降到容量的 [`CAPACITY_SHARE`]（且至少降 15%），发送节奏也不超过容量。
//!   - **突发超速**：平均速率远低于码率，丢包来自一阵一阵的大包（关键帧按很快的节奏摊开发，
//!     瞬间超过线路）。这时收到的速率不代表线路容量，只把发送节奏压慢 20%，码率小降 15%。
//!
//!   画面原本几乎不动、突然大变时，第一个报告一律按突发算（丢了一半以上除外）：那半秒的平均速率
//!   说明不了线路容量。下一个报告还是塞满才算持续超速。
//!
//!   降完等 [`DECREASE_HOLD`] 再看（丢得很重时只等 [`HEAVY_DECREASE_HOLD`]）。
//! - 公网开流、请求解码恢复时，可临时从较低的码率起步。桌面低流量时等到有实际负载才继续试探。
//!   试探中或刚开始出现大流量时，若补发突然密集则提前降速。
//!   若恢复帧排队，等恢复请求停止且低负载反馈正常后再继续试探。测出拥塞时立即交回常规控制。
//! - 常规控制中，丢包低于 [`CLEAN_LOSS`] 持续 [`INCREASE_AFTER`]，并且画面确实用满了当前码率：往上加一档。
//!   离已知的容量还远时加 10%；接近容量时要干净 [`PROBE_AFTER`] 才加 5%，小心试探；
//!   画面基本不动时不加（没法验证线路过不过得了）。容量 [`CAPACITY_EXPIRY`] 没被验证就作废（线路可能变好了）。
//! - 突发或补发造成的下降没有测出线路上限，所以线路干净 [`RESTORE_AFTER`] 后逐步恢复到原来的码率，不要求画面
//!   用满。放慢节奏后仍然大量丢包，就只恢复到降码率前后的中间。刚恢复又遇到突发，等待时间翻倍（最多 [`RESTORE_AFTER_MAX`]）。
//! - 画面几乎不动时丢的包和码率无关，不降码率，只用来估计线路自己的丢包率（底噪）。降完以后发的
//!   已经比线路证实能过的少、却还在丢，也算底噪。底噪高的线路上，丢包要明显超过底噪、
//!   而且连着两个报告都这样，才算塞满：无线线路的丢包常常一来就是一串。
//! - 持续超速降下来以后，画面要是一直不动，就没有机会验证线路能过多少。线路干净一阵后也慢慢往回加：
//!   有底噪时那次多半是误判，很快开始；没有底噪时先等 [`LIMIT_RETRY_AFTER`]，加完又塞满就翻倍再等。
//! - 线路之前就有零星丢包时，丢包达到 [`CONGESTED_LOSS`] 的第一个报告先不算塞满（丢了一半以上除外），
//!   下一个报告还是这样才降：无线线路的丢包一来就是一串，不能当成带宽不够。干净的线路突然重丢，多半真是
//!   变窄了，照旧马上降。和底噪不同，这里画面在动时的丢包也算；重丢的报告本身不算零星丢包。
//! - 介于两者之间：不动，零星丢包交给冗余包和重传；但如果是刚加完一档就开始丢，说明这一档超过了线路，
//!   退回去，[`RETRY_AFTER_REVERT`] 之后再试，连着退回一次等待时间就翻一倍（最多 [`RETRY_AFTER_REVERT_MAX`]）。
//! - 2 分钟里因为持续超速降了 [`LIMITED_CUTS`] 次以上，或者持续满载且码率一直不到档位的 60%：
//!   [`RateController::bandwidth_limited`] 为真，控制端据此提示降分辨率。
//!
//! 2026-12-10 放慢了调整节奏：原来降完 1 秒就能再降、干净 3 秒就往上加，45 Mbps 的线路上码率在
//! 31～46 Mbps 之间来回锯齿，每次往上试都丢一阵包、画面糊一下。
//!
//! 2026-12-24 静止画面的零星丢包不再降码率，静止时也能恢复：原来一条丢包约 5% 的公网线路，63 秒里
//! 从 36 Mbps 降到 1.5 Mbps，线路好了以后因为桌面不动，20 分钟都停在 4 Mbps 以下。
//!
//! 2026-12-23 区分了突发和持续超速、加上恢复：原来看静止桌面时切一次窗口，码率就从 24 Mbps 降到
//! 11 Mbps，之后画面很少用满，9 分钟才回到 16 Mbps，下次切窗口又糊。
//!
//! 2026-12-09 加的。之前码率固定按档位走：公网一条约 45 Mbps 的线路上看 2K 画面，主机实际发出约
//! 70 Mbps（档位码率加关键帧、冗余包和重传），丢包 36%，画面 3 分钟一直是 0 帧。

use std::time::{Duration, Instant};

use crate::redundancy::{CLEAN, RecentLoss};

/// 码率最低降到这么多。
pub const MIN_BITRATE_KBPS: u32 = 1_500;
/// 一个报告周期里丢包达到这个比例，就认为线路塞满了。
pub const CONGESTED_LOSS: f64 = 0.08;
/// 丢包低于这个比例算干净。
pub const CLEAN_LOSS: f64 = 0.02;
/// 满负载丢包达到这个比例时暂停重传，防止补发加重拥塞。
pub const HEAVY_LOSS: f64 = 0.20;
/// 一个周期里包太少（画面几乎不动）时，丢包比例不可靠，不据此降码率。
const MIN_PACKETS: u32 = 30;
/// 降过一次后至少等这么久再降：让新码率生效、排着队的包发完，也不要一阵丢包就连降好几次。
const DECREASE_HOLD: Duration = Duration::from_secs(2);
/// 丢包达到 [`HEAVY_LOSS`] 时只等这么久：线路已经塞死了，等久了画面会冻住。
const HEAVY_DECREASE_HOLD: Duration = Duration::from_millis(1000);
/// 连续干净这么久才往上加一档。
const INCREASE_AFTER: Duration = Duration::from_secs(5);
/// 连着几档都没丢包之后，只等这么久。
const CLIMB_AFTER: Duration = Duration::from_secs(3);
/// 已经接近测出的线路容量时，要连续干净这么久才往上试探：每次试过头都会丢一阵包。
const PROBE_AFTER: Duration = Duration::from_secs(20);
/// 加一档后马上开始丢包、退回去之后，隔这么久才再试着往上加。
const RETRY_AFTER_REVERT: Duration = Duration::from_secs(30);
/// 突发造成的下降，线路干净这么久后开始恢复，每次加四分之一。
const RESTORE_AFTER: Duration = Duration::from_secs(5);
const RESTORE_AFTER_MAX: Duration = Duration::from_secs(240);
/// 恢复后这么久之内又遇到突发，说明恢复得太早。
const RESTORE_PROVEN: Duration = Duration::from_secs(60);
/// 收到的速率不到码率的三成算画面几乎不动；这之后一秒多以内开始塞满，算从静止突然大变
/// （中间可能隔一个变化到一半的报告）。
const QUIET_SHARE: f64 = 0.3;
const QUIET_RECENT: Duration = Duration::from_millis(1200);
/// 连同丢掉的算上，发出的还不到码率的这个比例：丢包不可能是码率太高造成的。
const IDLE_SHARE: f64 = 0.1;
/// 底噪每次只采信一点；单次最多按 [`NOISE_SAMPLE_MAX`] 算，突发的尾巴落进静止的报告时不会带偏。
const NOISE_WEIGHT: f64 = 0.1;
const NOISE_SAMPLE_MAX: f64 = 0.1;
/// 底噪到这个程度，就认为线路自己在丢包；这么久之内的都算。
const NOISY: f64 = 0.015;
const NOISY_RECENT: Duration = Duration::from_secs(60);
/// 丢包超过底噪的这么多倍才算塞满，但门槛最高到 [`HEAVY_LOSS`]。
const NOISE_MARGIN: f64 = 3.0;
/// 持续超速降下来后，画面一直不动时，线路干净这么久开始往回加。加完又塞满就翻倍，最多等
/// [`LIMIT_RETRY_AFTER_MAX`]；线路本来就在零星丢包时，那次多半是误判，只等 [`NOISY_RETRY_AFTER`]。
const LIMIT_RETRY_AFTER: Duration = Duration::from_secs(60);
const LIMIT_RETRY_AFTER_MAX: Duration = Duration::from_secs(900);
const NOISY_RETRY_AFTER: Duration = Duration::from_secs(10);
/// 之后每隔这么久加一步。
const LIMIT_RETRY_STEP: Duration = Duration::from_secs(20);
const NOISY_RETRY_STEP: Duration = Duration::from_secs(5);
/// 从静止突然大变时丢包达到这个比例，不用等下一个报告，直接按持续超速处理。
const SWAMPED_LOSS: f64 = 0.5;
/// 突发测出的发送节奏记这么久。突发之间常常隔几分钟，忘得太快每次都要重新丢一遍包。
const BURST_PACE_EXPIRY: Duration = Duration::from_secs(600);
/// 连着退回时等待时间翻倍，最多这么久。
const RETRY_AFTER_REVERT_MAX: Duration = Duration::from_secs(240);
/// [`LIMITED_WINDOW`] 里因线路塞满降了这么多次，就算线路带不动这一档。
const LIMITED_CUTS: usize = 3;
const LIMITED_WINDOW: Duration = Duration::from_secs(120);
/// 持续满载且码率一直低于档位的 [`LIMITED_SHARE`] 这么久，也算带不动。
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
/// 公网从 3.2 Mbps 起步后给出两档余量（4.8、7.2 Mbps）。桌面只有光标
/// 等小范围变化时缺少带宽样本，不能靠这类报告把编码器一路推到最高档。
const QUIET_RAMP_KBPS: u32 = 7_200;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ramp {
    Off,
    Active,
    // 试探时收到连续的恢复请求，暂时后退，尚未测得线路容量。
    Paused,
}

#[derive(Debug)]
pub struct RateController {
    /// 档位本来的码率，不会超过它
    ceiling: u32,
    current: u32,
    /// 开流和解码恢复期间，按接收报告逐步返回用户选择的档位。
    ramp: Ramp,
    last_rx_kbps: u32,
    /// 最近一次持续超速时实际通过的速率
    capacity: Option<(u32, Instant)>,
    /// 突发超速时压到的发送节奏上限
    pace_limit: Option<(u32, Instant)>,
    /// 突发时测出的节奏，比 `pace_limit` 记得久，只用来摊开大帧，不影响码率的判断
    burst_pace: Option<(u32, Instant)>,
    /// 画面最近一次几乎不动的时间
    quiet_at: Option<Instant>,
    /// 连着几个报告用满了码率
    loaded_reports: u32,
    /// 这一轮用满是从静止突然开始的，第一个报告已按突发处理
    loaded_from_quiet: bool,
    /// 突发或补发降码率之前的码率，线路干净后恢复到这里
    restore_to: Option<u32>,
    restore_wait: Duration,
    /// 持续超速降下来之前的码率。画面一直不动时慢慢恢复到这里
    before_limit: Option<u32>,
    limit_wait: Duration,
    /// 那次持续超速时线路自己也在丢包，测出的容量不可信
    limit_doubtful: bool,
    /// 静止时加上来的码率，还没有真正用满过
    unproven: bool,
    /// 画面几乎不动时的丢包率
    noise: f64,
    noisy_at: Option<Instant>,
    /// 连着几个报告丢包超过门槛
    congested_reports: u32,
    /// 最近的零星丢包率，画面动不动都算
    recent_loss: RecentLoss,
    /// 从什么时候起没再丢包。和 `clean_since` 不同，画面不动时也算
    calm_since: Option<Instant>,
    restored_at: Option<Instant>,
    last_decrease: Option<Instant>,
    last_change: Instant,
    clean_since: Option<Instant>,
    last_loss: f64,
    /// 低流量报告中的少量缺口不能证明线路已满。保留真实丢包率，单独判断能否补发。
    suspend_rtx: bool,
    /// 最近一次往上加的时刻和加之前的码率：加完就开始丢包时退回去
    last_increase: Option<(Instant, u32)>,
    /// 退回之后这段时间里不再往上加
    no_increase_until: Option<Instant>,
    /// 连着退回了几次（往上加的一档站住了就清零）
    revert_streak: u32,
    /// 最近因为线路塞满降码率的时刻（只留 [`LIMITED_WINDOW`] 内的）
    cuts: std::collections::VecDeque<Instant>,
    /// 连着加了几档都没丢包。越多加得越快，一有丢包或排队就清零
    climb: u32,
    /// 实测到了比记下的容量更高的速率：线路多半恢复了
    link_better: bool,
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
            ramp: Ramp::Off,
            last_rx_kbps: 0,
            capacity: None,
            pace_limit: None,
            burst_pace: None,
            quiet_at: None,
            loaded_reports: 0,
            loaded_from_quiet: false,
            restore_to: None,
            restore_wait: RESTORE_AFTER,
            before_limit: None,
            limit_wait: LIMIT_RETRY_AFTER,
            limit_doubtful: false,
            unproven: false,
            noise: 0.0,
            noisy_at: None,
            congested_reports: 0,
            recent_loss: RecentLoss::default(),
            calm_since: None,
            restored_at: None,
            last_decrease: None,
            last_change: now,
            clean_since: None,
            last_loss: 0.0,
            suspend_rtx: false,
            last_increase: None,
            no_increase_until: None,
            revert_streak: 0,
            cuts: std::collections::VecDeque::new(),
            climb: 0,
            link_better: false,
            low_since: None,
            count_cuts_from: now + LIMITED_SETTLE,
        }
    }

    /// 线路带不动当前档位：2 分钟里因为塞满降了好几次（开流后头 15 秒找容量时的不算），
    /// 或者满载时码率长时间不到档位的 60%。
    /// 控制端据此提示用户降分辨率（降码率只能把画面压糊，降分辨率同样码率下更清楚）。
    pub fn bandwidth_limited(&self, now: Instant) -> bool {
        let recent = self.cuts.iter().filter(|&&t| now.saturating_duration_since(t) < LIMITED_WINDOW).count();
        recent >= LIMITED_CUTS || self.low_since.is_some_and(|t| now.saturating_duration_since(t) >= LIMITED_LOW_FOR)
    }

    fn note_level(&mut self, now: Instant) {
        // 剔除填充后，静止桌面可能只占几百 kbps。即使之前降过码率，
        // 等待画面开始运动的时间也不能算作「满载但带不动」。
        if self.ramp == Ramp::Off && self.loaded_reports > 0
            && f64::from(self.current) < f64::from(self.ceiling) * LIMITED_SHARE
        {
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

    pub fn suspend_rtx(&self) -> bool {
        self.suspend_rtx
    }

    /// 档位变了（换分辨率、帧率、画质）：上限跟着变。已知线路容量时直接从容量允许的码率开始，
    /// 不再冲一次满档位。
    pub fn set_ceiling(&mut self, ceiling_kbps: u32, now: Instant) {
        self.ceiling = ceiling_kbps;
        self.last_rx_kbps = 0;
        self.ramp = Ramp::Off;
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
        self.quiet_at = None;
        self.loaded_reports = 0;
        self.loaded_from_quiet = false;
        self.restore_to = None;
        self.restore_wait = RESTORE_AFTER;
        // 从容量允许的码率开始的，画面不动时也要能回到档位
        self.before_limit = (self.current < ceiling_kbps).then_some(ceiling_kbps);
        self.unproven = false;
        self.calm_since = None;
        self.restored_at = None;
        self.suspend_rtx = false;
        self.last_loss = 0.0;
        self.last_increase = None;
        self.no_increase_until = None;
        self.revert_streak = 0;
        self.climb = 0;
        self.link_better = false;
        // 换了档位（比如刚降了分辨率）：之前的“带不动”不算数了
        self.cuts.clear();
        self.low_since = None;
        self.count_cuts_from = now + LIMITED_SETTLE;
    }

    /// 仅在编码器需要、且未测出线路上限的公网开流阶段使用。
    pub(crate) fn start_ramp(&mut self, initial: u32, now: Instant) {
        if self.capacity.is_none() && initial < self.current {
            self.current = initial.max(MIN_BITRATE_KBPS).min(self.ceiling);
            // 一次突发只限制发包节奏，不能据此跳过切档后的慢启动。
            // 保留刚才的限制，在收到恢复反馈前不快速提速。
            self.ramp = if self.pace_limit.is_some() { Ramp::Paused } else { Ramp::Active };
            // 进入恢复阶段后，之前一次常规上调的回退点可能比现在更高。
            self.last_increase = None;
            self.restore_to = None;
            self.last_change = now;
            self.clean_since = None;
        }
    }

    /// 用最近收到的速率给恢复或定期刷新的关键帧和紧随的几帧留出余量。
    /// 这只是短时调整，稀疏桌面的接收速率不能当成线路容量。
    pub(crate) fn prepare_refresh(&mut self, initial: u32, backlogged: bool, now: Instant) -> Option<u32> {
        if self.ramp == Ramp::Paused {
            self.last_change = now;
            return None;
        }
        if self.current <= initial || self.pace_cap_kbps().is_some() {
            return None;
        }
        // 关键帧发完后，试探要是又被一次突发打断，也要回到现在的码率
        let restore_to = self.restore_to.max(Some(self.current));
        if self.ramp == Ramp::Active && backlogged {
            // 还在试探时就发生排队和解码中断，退回两个启动档，暂停快速上调。
            self.current = (self.current * 4 / 9).max(initial);
            self.ramp = Ramp::Paused;
            self.last_change = now;
            self.clean_since = None;
            self.last_decrease = Some(now);
            self.pace_limit = Some((self.current * 3 / 2, now));
        } else {
            let target = initial.max(self.last_rx_kbps / 2);
            if target >= self.current {
                return None;
            }
            self.start_ramp(target, now);
        }
        self.restore_to = restore_to;
        Some(self.current)
    }

    /// 优先等控制端报告这一档的收包情况。旧控制端不反馈时由主机统计定时器兜底。
    /// 开流期间若发生拥塞，立即转入常规反馈控制，不能在降码率后继续提速。
    pub(crate) fn advance_ramp(&mut self, now: Instant, feedback: bool) -> Option<u32> {
        let interval = Duration::from_millis(if feedback { 400 } else { 1200 });
        if self.ramp != Ramp::Active || now.saturating_duration_since(self.last_change) < interval {
            return None;
        }
        self.current = (self.current + self.current / 2).min(self.ceiling);
        if self.current >= self.ceiling {
            self.ramp = Ramp::Off;
        }
        self.last_change = now;
        Some(self.current)
    }

    /// 公网试探带宽或达到档位上限后，连续补发会抢占新画面的发送额度。接收报告每 500 ms
    /// 才到一次，期间队列可能已经过期。每 100 ms 检查一次补发数量，约占
    /// 此档预期包量的 6%（按每包约 1100 字节估算）就暂退，不据此认定线路容量。
    /// 低码率下至少要有 8 次补发，避免随机缺几片就提前停止提速。
    pub(crate) fn back_off_for_repairs(
        &mut self,
        repairs: u64,
        initial: u32,
        last_keyframe: Instant,
        now: Instant,
    ) -> Option<u32> {
        // 提速到顶后，开始滚动才可能第一次真正用满带宽。此时也应及时退让。
        // 已经退过或已有容量估计时，交给正常的拥塞反馈，避免同一批补发连续降速。
        let untested_ceiling = self.current == self.ceiling && self.pace_cap_kbps().is_none();
        // 恢复帧已经单独预留了带宽。等一个接收报告周期和一个完整的补发样本，
        // 避免同一张关键帧的补发再次降码率。正常的拥塞报告始终生效。
        if now.saturating_duration_since(last_keyframe) < Duration::from_millis(600)
            || (self.ramp != Ramp::Active && !untested_ceiling) || self.current <= initial
            || repairs < u64::from((self.current / 1_400).max(8))
            || self.last_rx_kbps < self.current / 3
        {
            return None;
        }
        self.remember_for_restore(now);
        // 用上一个有效报告留出冗余和补发空间，低流量桌面的零星重传不触发。
        let mut target = self.last_rx_kbps.min(self.current) * 4 / 5;
        if untested_ceiling && self.recently_quiet(now) {
            // 画面刚才几乎不动，上一个有效报告可能是很久以前的，不能照它一下降到底
            target = target.max(self.current / 4 * 3);
        }
        self.current = target.max(initial);
        self.ramp = Ramp::Off;
        self.last_increase = None;
        self.last_change = now;
        self.last_decrease = Some(now);
        self.clean_since = None;
        self.climb = 0;
        self.note_level(now);
        Some(self.current)
    }

    fn recently_quiet(&self, now: Instant) -> bool {
        self.quiet_at.is_some_and(|at| now.saturating_duration_since(at) < QUIET_RECENT)
    }

    /// 因为突发或补发要降码率了，记下现在的，之后恢复。
    fn remember_for_restore(&mut self, now: Instant) {
        self.restore_to = self.restore_to.max(Some(self.current));
        self.restore_wait = match self.restored_at {
            Some(at) if now.saturating_duration_since(at) < RESTORE_PROVEN => (self.restore_wait * 2).min(RESTORE_AFTER_MAX),
            Some(_) => RESTORE_AFTER,
            // 还没开始恢复，仍是同一轮
            None => self.restore_wait,
        };
        self.restored_at = None;
        self.calm_since = None;
    }

    /// 测出了线路容量要降码率了，记下现在的。画面一直不动就没法靠用满来证明线路变好，到时慢慢试着恢复。
    fn remember_before_limit(&mut self, now: Instant) {
        self.before_limit = self.before_limit.max(self.restore_to).max(Some(self.current));
        // 从现在起重新等线路干净：靠排队发现的拥塞可能一个包都没丢，之前的稳定时间不能算进去
        self.calm_since = None;
        if std::mem::take(&mut self.unproven) {
            self.limit_wait = (self.limit_wait * 2).min(LIMIT_RETRY_AFTER_MAX);
        }
        // 已经恢复过一次、又塞满了，就是真的窄，不管有没有底噪
        self.limit_doubtful = self.noisy(now) && self.limit_wait == LIMIT_RETRY_AFTER;
        self.restore_to = None;
    }

    fn noisy(&self, now: Instant) -> bool {
        self.noisy_at.is_some_and(|at| now.saturating_duration_since(at) < NOISY_RECENT)
    }

    /// 画面一直不动、线路也一直干净：把测出容量后降掉的码率慢慢加回来。
    fn restore_after_limit(&mut self, now: Instant) -> Option<RateChange> {
        let target = self.before_limit?.min(self.ceiling);
        if self.current >= target {
            self.before_limit = None;
            return None;
        }
        let (wait, step) = if self.limit_doubtful {
            (NOISY_RETRY_AFTER, NOISY_RETRY_STEP)
        } else {
            (self.limit_wait, LIMIT_RETRY_STEP)
        };
        if self.restore_to.is_some() || self.ramp != Ramp::Off
            || !self.calm_since.is_some_and(|at| now.saturating_duration_since(at) >= wait)
            || now.saturating_duration_since(self.last_change) < step
            || self.no_increase_until.is_some_and(|t| now < t)
        {
            return None;
        }
        self.capacity = None;
        self.unproven = true;
        self.last_increase = Some((now, self.current));
        self.current = (self.current + self.current / 4).min(target);
        self.last_change = now;
        self.restored_at = Some(now);
        Some(RateChange::Increase)
    }

    /// 突发时冲过了线路：发送节奏压低两成。
    fn slow_pacing(&mut self, pace_kbps: u32, now: Instant) {
        let limit = self.pace_limit.map_or(pace_kbps, |(p, _)| p.min(pace_kbps));
        self.pace_limit = Some((limit / 10 * 8, now));
        self.burst_pace = self.pace_limit;
    }

    /// 线路干净了一阵：把突发造成的下降补回来一些。
    fn restore(&mut self, now: Instant, link_reliable: bool) -> Option<RateChange> {
        let target = self.restore_to?.min(self.ceiling);
        if self.current >= target {
            // 刚加上来的一档还可能因为丢包退回去，站稳了才算恢复完
            if self.last_increase.is_none_or(|(at, _)| now.saturating_duration_since(at) >= INCREASE_AFTER) {
                self.restore_to = None;
            }
            return None;
        }
        // 每一步只等 5 秒，翻倍的等待只用在第一步
        let wait = if self.restored_at.is_some() { RESTORE_AFTER } else { self.restore_wait };
        let long_enough = |at: Instant| now.saturating_duration_since(at) >= wait;
        let probing = match self.ramp {
            Ramp::Off => false,
            Ramp::Paused => !link_reliable,
            Ramp::Active => true,
        };
        if probing || self.capacity.is_some()
            || !self.calm_since.is_some_and(long_enough) || !long_enough(self.last_change)
            || self.no_increase_until.is_some_and(|t| now < t)
        {
            return None;
        }
        self.last_increase = Some((now, self.current));
        self.current = (self.current + self.current / 4).min(target);
        self.last_change = now;
        self.restored_at = Some(now);
        Some(RateChange::Increase)
    }

    /// 实际用的发送节奏上限（kbps）：[`Self::pace_cap_kbps`]，再加上以前突发时测出的节奏。
    pub(crate) fn pacing_kbps(&self) -> Option<u32> {
        let burst = self.burst_pace.map(|(p, _)| p.max(self.current + self.current / 10));
        match (self.pace_cap_kbps(), burst) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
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

    /// 数据在线路或 QUIC 缓冲里持续排队：缓冲大的线路要排满才开始丢包，等看到丢包，画面已经晚了几百毫秒。
    /// `offered_kbps` 是排队期间交给发送队列的速率，`sustained` 表示连着两个报告都在排队。
    pub(crate) fn on_queue(&mut self, now: Instant, rx_kbps: u32, offered_kbps: u32, sustained: bool) -> Option<RateChange> {
        if rx_kbps == 0 || self.last_decrease.is_some_and(|t| now.saturating_duration_since(t) < HEAVY_DECREASE_HOLD) {
            return None;
        }
        // 发得不多、收到的也不少：排队的是别人的流量，静止桌面的低速率不能当成线路容量
        let ours = f64::from(rx_kbps) >= f64::from(self.current) * BUSY_SHARE
            || f64::from(offered_kbps) > f64::from(rx_kbps) * 1.15;
        if !ours {
            return None;
        }
        let target = (self.current - self.current * 15 / 100).min(share_of(rx_kbps));
        if sustained {
            self.remember_before_limit(now);
            self.capacity = Some((rx_kbps.max(MIN_BITRATE_KBPS), now));
            if now >= self.count_cuts_from {
                self.cuts.push_back(now);
            }
        } else {
            // 也可能只是一张特别大的帧：先降下来，线路没事就很快恢复
            self.remember_for_restore(now);
        }
        self.current = target.max(MIN_BITRATE_KBPS).min(self.ceiling);
        self.ramp = Ramp::Off;
        self.climb = 0;
        self.link_better = false;
        self.last_increase = None;
        self.clean_since = None;
        self.last_decrease = Some(now);
        self.last_change = now;
        self.note_level(now);
        Some(if sustained { RateChange::Decrease } else { RateChange::BurstDecrease })
    }

    /// 线路刚断过一下：这份报告里的丢包和速率说明不了带宽，不记容量。
    /// 只小降一档，线路干净就恢复；要是恢复后真的变窄了，后面的报告会照常处理。
    pub(crate) fn on_interruption(&mut self, now: Instant) -> Option<RateChange> {
        self.clean_since = None;
        self.calm_since = None;
        self.last_increase = None;
        self.loaded_reports = 0;
        if self.ramp == Ramp::Active {
            // 还在从低码率往上试，停在这一档，等下一个正常的报告
            self.last_change = now;
            return None;
        }
        if self.last_decrease.is_some_and(|t| now.saturating_duration_since(t) < DECREASE_HOLD) {
            return None;
        }
        self.remember_for_restore(now);
        self.current = (self.current - self.current * 15 / 100).max(MIN_BITRATE_KBPS).min(self.ceiling);
        self.last_decrease = Some(now);
        self.last_change = now;
        self.note_level(now);
        Some(RateChange::BurstDecrease)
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
        if self.burst_pace.is_some_and(|(_, at)| now.saturating_duration_since(at) >= BURST_PACE_EXPIRY) {
            self.burst_pace = None;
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
        if link_reliable {
            self.last_rx_kbps = rx_kbps;
        }
        let loss = if on_wire > 0 { f64::from(lost) / f64::from(on_wire) } else { 0.0 };
        // 之前就在零星丢包。重丢的报告不记：它可能正是塞满了
        let scattered = self.recent_loss.get(now) >= CLEAN;
        if link_reliable && loss < CONGESTED_LOSS {
            self.recent_loss.note(now, loss);
        }
        // 桌面小包与关键帧交替出现。实测 16 Mbps 档的一个报告只收到 22 包，
        // 缺 8 包，不能把这半秒的 324 kbps 当成线路上限。重丢包时还原发送
        // 负载，真正的窄带瓶颈（如 24 Mbps 发往 5 Mbps）仍能在一次报告内降速。
        let busy_kbps = f64::from(self.current) * BUSY_SHARE;
        let busy = f64::from(rx_kbps) >= busy_kbps;
        let offered_busy = received != 0
            && f64::from(rx_kbps) * f64::from(on_wire) >= busy_kbps * f64::from(received);
        // 几乎没发什么，丢了就是线路自己的毛病。丢掉一半以上时不算：线路可能快断了
        let idle = received != 0
            && loss < SWAMPED_LOSS
            && f64::from(rx_kbps) * f64::from(on_wire) < f64::from(self.current) * IDLE_SHARE * f64::from(received);
        // 降完有一阵了，发的比线路证实能过的还少
        let below_capacity = received != 0 && loss < SWAMPED_LOSS
            && self.capacity.is_some_and(|(cap, _)| {
                f64::from(rx_kbps) * f64::from(on_wire) < f64::from(cap) * 0.9 * f64::from(received)
            })
            && self.last_decrease.is_some_and(|t| now.saturating_duration_since(t) >= HEAVY_DECREASE_HOLD);
        if (idle || below_capacity) && link_reliable {
            self.noise += (loss.min(NOISE_SAMPLE_MAX) - self.noise) * NOISE_WEIGHT;
            if self.noise >= NOISY {
                self.noisy_at = Some(now);
            }
        }
        let noisy = self.noisy(now);
        let congested_loss =
            if noisy { (self.noise * NOISE_MARGIN).clamp(CONGESTED_LOSS, HEAVY_LOSS) } else { CONGESTED_LOSS };
        self.congested_reports =
            if link_reliable && !idle && loss >= congested_loss { self.congested_reports + 1 } else { 0 };
        // 线路本来就在丢包时，偶尔一串丢包也不算：第一个重丢的报告不降码率
        let unconfirmed = (noisy || scattered) && loss < SWAMPED_LOSS && self.congested_reports == 1;
        // 有底噪时还当作干净
        let tolerated = noisy && unconfirmed;
        // 有底噪的线路上等不到完全不丢包
        let clean_loss = if noisy { congested_loss } else { CLEAN_LOSS };
        let clean = loss < clean_loss || tolerated;
        self.suspend_rtx = !unconfirmed && link_reliable && loss >= HEAVY_LOSS && offered_busy;
        let hold = if loss >= HEAVY_LOSS { HEAVY_DECREASE_HOLD } else { DECREASE_HOLD };
        let own_share = if total > 0 { f64::from(own_drops) / f64::from(total) } else { 0.0 };
        // 画面从几乎不动突然大变，这是第一个塞满的报告
        self.loaded_reports = if link_reliable && (busy || offered_busy) { self.loaded_reports + 1 } else { 0 };
        let from_quiet = self.loaded_reports == 1 && loss < SWAMPED_LOSS && self.recently_quiet(now);
        // 突发之后马上又塞满，才确定是持续超速：不等上一次降码率的间隔
        let confirmed = self.loaded_reports == 2 && self.loaded_from_quiet;
        if self.loaded_reports < 2 {
            self.loaded_from_quiet = from_quiet;
        }
        if self.loaded_reports == 0 && f64::from(rx_kbps) < f64::from(self.current) * QUIET_SHARE {
            self.quiet_at = Some(now);
        }
        if !clean || own_share >= CLEAN_LOSS {
            self.calm_since = None;
            self.climb = 0;
            self.link_better = false;
        } else if total > 0 {
            self.calm_since.get_or_insert(now);
        }
        if (link_reliable && !idle && !clean && !unconfirmed && loss >= congested_loss) || (reliable && own_share >= CONGESTED_LOSS) {
            self.ramp = Ramp::Off;
        } else if self.ramp == Ramp::Paused && link_reliable && !busy && loss < CLEAN_LOSS
            && own_share < CLEAN_LOSS && self.capacity.is_none()
            && now.saturating_duration_since(self.last_change) >= INCREASE_AFTER
        {
            // 恢复帧排队只说明当时的突发太大。回到低流量桌面后，常规的满载提速
            // 永远不会触发。等恢复请求停止且反馈正常，再从退回的档位重新试探。
            self.pace_limit = None;
            self.ramp = Ramp::Active;
        }
        if self.ramp == Ramp::Active {
            // 持续收到低负载报告时，统计定时器也不能把它当成旧控制端没有反馈。
            // 画面开始运动且用到当前预算的一半后，用下一个正常报告继续提速。
            if loss >= CLEAN_LOSS || own_share >= CONGESTED_LOSS
                || (self.current >= QUIET_RAMP_KBPS && rx_kbps < self.current / 2)
            {
                self.last_change = now;
            } else if received > 0 && self.advance_ramp(now, true).is_some() {
                self.last_loss = loss;
                return Some(RateChange::Increase);
            }
        }
        if reliable && own_share >= CONGESTED_LOSS && loss < CONGESTED_LOSS {
            self.clean_since = None;
            self.last_increase = None;
            self.last_loss = loss;
            // 发送节奏被（可能已经过时的）容量估计或突发限制卡住了：放开，按码率本身的节奏发。
            // 线路真的窄的话，接下来会看到线路丢包，再重新测
            if self.capacity.is_some() || self.pace_limit.is_some() || self.burst_pace.is_some() {
                self.capacity = None;
                self.pace_limit = None;
                self.burst_pace = None;
                self.last_change = now;
                return Some(RateChange::PaceRelaxed);
            }
            // 节奏没被卡还在丢：编码器出得比码率多太多，小降一档
            if self.last_decrease.is_some_and(|t| now.saturating_duration_since(t) < DECREASE_HOLD) {
                return None;
            }
            self.remember_for_restore(now);
            self.current = (self.current - self.current * 15 / 100).max(MIN_BITRATE_KBPS).min(self.ceiling);
            self.last_decrease = Some(now);
            self.last_change = now;
            return Some(RateChange::BurstDecrease);
        }
        if let Some(change) = self.restore(now, link_reliable) {
            self.last_loss = loss;
            return Some(change);
        }
        if idle && let Some(change) = self.restore_after_limit(now) {
            self.last_loss = loss;
            return Some(change);
        }
        // 样本不足时不能靠局部的高接收速率推断链路干净。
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
        if idle && !clean {
            self.clean_since = None;
            return None;
        }
        // 收到的速率和发送节奏差不多：是主机自己摊得慢，收到的速率说明不了线路能过多少
        let pace_bound = f64::from(pace_kbps) <= f64::from(rx_kbps) * 1.15;

        if !clean && !unconfirmed && loss >= congested_loss {
            self.clean_since = None;
            self.last_increase = None;
            // 前一次突发后已经放慢了节奏，这次还是丢得多：原来的码率线路多半带不动，恢复时少恢复一些
            let too_high = from_quiet && loss >= HEAVY_LOSS && self.burst_pace.is_some();
            let sustained = !pace_bound && !from_quiet && (busy || (loss >= HEAVY_LOSS && offered_busy));
            if sustained {
                // 塞满时收到的速率就是线路能过的量
                self.capacity = Some((rx_kbps.max(MIN_BITRATE_KBPS), now));
            } else if from_quiet && !pace_bound {
                // 补发太多时可能刚降过码率，下面会直接返回，节奏也要先记下
                self.slow_pacing(pace_kbps, now);
            }
            if !(sustained && confirmed) && self.last_decrease.is_some_and(|t| now.saturating_duration_since(t) < hold) {
                return None;
            }
            let mut target = self.current - self.current * 15 / 100;
            let change = if sustained {
                target = target.min(share_of(rx_kbps));
                self.remember_before_limit(now);
                RateChange::Decrease
            } else {
                self.remember_for_restore(now);
                if from_quiet {
                    // 线路窄得多时也别等到下一个报告才明显降下来
                    target = target.min((f64::from(self.current) * (1.0 - loss)) as u32);
                    if too_high {
                        // 剩下的一半不急着恢复，和持续超速一样等线路干净得更久
                        self.before_limit = self.before_limit.max(self.restore_to);
                        self.limit_doubtful = self.noisy(now) && self.limit_wait == LIMIT_RETRY_AFTER;
                        self.restore_to = Some(target.midpoint(self.current));
                    }
                }
                if !pace_bound && !from_quiet {
                    self.slow_pacing(pace_kbps, now);
                }
                RateChange::BurstDecrease
            };
            self.current = target.max(MIN_BITRATE_KBPS).min(self.ceiling);
            self.last_decrease = Some(now);
            self.last_change = now;
            // 切窗口时的突发或稀疏画面的少量缺包，不说明线路带不动这一档。
            if now >= self.count_cuts_from && sustained {
                self.cuts.push_back(now);
            }
            return Some(change);
        }
        if !clean {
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

        if tolerated {
            return None;
        }
        // 干净：线路过得了比记下的容量更多，说明容量估低了
        if let Some((cap, _)) = self.capacity
            && rx_kbps > cap
        {
            self.capacity = Some((rx_kbps, now));
            self.link_better = true;
        }
        if busy && (self.unproven || self.current >= self.ceiling) {
            // 真的用满了还没丢包，加上来的码率站住了
            self.unproven = false;
            self.limit_wait = LIMIT_RETRY_AFTER;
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
        // 接近已知容量、又没有迹象说明线路变好时，每一步都小心；否则越加越快：
        // 限速解除后按固定的 10% 往上爬，从 7 Mbps 回到 48 Mbps 要两分多钟
        let (percent, wait) = match (near_capacity, self.climb) {
            (true, _) if !self.link_better => (5, PROBE_AFTER),
            (true, n) => (5 + 5 * n.min(3), (PROBE_AFTER / (1 << n.min(2))).max(INCREASE_AFTER)),
            (false, 0 | 1) => (10, INCREASE_AFTER),
            (false, 2) => (15, INCREASE_AFTER),
            (false, n) => (15 + 5 * (n - 2).min(2), CLIMB_AFTER),
        };
        if self.current >= self.ceiling
            || !busy
            || now.saturating_duration_since(since) < wait
            || now.saturating_duration_since(self.last_change) < wait
            || self.no_increase_until.is_some_and(|t| now < t)
        {
            return None;
        }
        let step = self.current * percent / 100;
        // 在已知容量附近试探不算：线路还是原来那样，容量一过期就大步往上会冲过头
        if !near_capacity || self.link_better {
            self.climb += 1;
        }
        self.ramp = Ramp::Off;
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

    /// 静止桌面的报告：60 个小包，其中丢 `lost` 个。
    fn idle_report(rc: &mut RateController, t: Instant, lost: u32) {
        rc.on_report(t, 60 - lost, lost, 0, 110, PACE);
    }

    #[test]
    fn scattered_loss_on_a_still_desktop_does_not_lower_the_bitrate() {
        let start = Instant::now();
        let mut rc = RateController::new(36_000, start);
        for i in 0..240u32 {
            idle_report(&mut rc, start + Duration::from_millis(500) * i, if i % 4 == 0 { 6 } else { 2 });
        }
        assert_eq!((rc.current_kbps(), rc.capacity_kbps()), (36_000, None));
        // 真的塞满了，仍然一两个报告内降下来
        let t = start + Duration::from_secs(120);
        for i in 0..2u32 {
            rc.on_report(t + Duration::from_millis(500) * i, 210, 1_300, 0, 5_000, PACE);
        }
        assert!(rc.current_kbps() <= 5_000, "{}", rc.current_kbps());
    }

    /// 2026-12-24 公网日志：线路丢约 5%，主机的调整依据（第几秒、丢、总、自己丢、收到的速率、发送节奏）。
    /// 其余时间按静止桌面、每 60 个包丢 2 个补上。
    #[test]
    fn a_lossy_spell_on_a_mostly_still_desktop_barely_lowers_the_bitrate() {
        const LOG: [(f64, u32, u32, u32, u32, u32); 22] = [
            (42.6, 108, 464, 0, 10_933, 60_000), (44.6, 6, 58, 0, 116, 48_000), (50.1, 42, 296, 0, 4_579, 38_400),
            (52.6, 8, 66, 0, 424, 30_720), (55.1, 44, 311, 0, 5_256, 24_576), (60.6, 60, 456, 0, 9_545, 19_656),
            (63.1, 34, 310, 0, 5_007, 15_720), (65.1, 22, 179, 0, 2_647, 12_697), (79.0, 18, 217, 0, 3_128, 10_793),
            (81.0, 23, 255, 0, 4_421, 9_175), (83.0, 6, 58, 0, 123, 7_799), (85.0, 49, 299, 0, 5_920, 30_000),
            (91.0, 8, 60, 0, 156, 24_000), (94.0, 86, 307, 0, 7_483, 19_200), (96.0, 10, 60, 0, 136, 12_288),
            (100.0, 33, 189, 0, 2_815, 9_824), (102.5, 182, 264, 0, 6_535, 30_000), (105.0, 54, 199, 0, 5_132, 24_000),
            (113.0, 32, 299, 0, 6_045, 19_200), (138.0, 168, 486, 18, 6_141, 7_856), (154.5, 9, 64, 0, 1_068, 15_360),
            (180.0, 13, 113, 0, 1_641, 24_000),
        ];
        let start = Instant::now();
        let mut rc = RateController::new(36_000, start);
        let mut log = LOG.iter().peekable();
        let mut low = u32::MAX;
        for i in 40..400u32 {
            let t = start + Duration::from_millis(500) * i;
            if let Some(&&(_, lost, total, own, rx, pace)) = log.peek().filter(|e| f64::from(i) * 0.5 >= e.0) {
                log.next();
                rc.on_report(t, total - lost, lost, own, rx, pace);
            } else {
                idle_report(&mut rc, t, 2);
            }
            low = low.min(rc.current_kbps());
        }
        assert!(log.next().is_none());
        assert!(low >= 25_000, "{low}");
        assert_eq!(rc.current_kbps(), 36_000);
    }

    #[test]
    fn a_doubtful_cut_is_undone_on_a_still_desktop() {
        let start = Instant::now();
        let mut rc = RateController::new(36_000, start);
        for i in 0..20u32 {
            idle_report(&mut rc, start + Duration::from_millis(500) * i, 3);
        }
        // 正在动的时候线路有几秒只过得了 2 Mbps，码率降到底
        for i in 20..28u32 {
            lossy_report(&mut rc, start + Duration::from_millis(500) * i, 2_000, 0.0);
        }
        assert!(rc.current_kbps() < 5_000, "{}", rc.current_kbps());
        // 线路好了，桌面一直没动
        let mut last = rc.current_kbps();
        let mut back = None;
        for i in 28..628u32 {
            idle_report(&mut rc, start + Duration::from_millis(500) * i, 0);
            assert!(rc.current_kbps() <= last + last / 4, "一次最多加四分之一");
            last = rc.current_kbps();
            if last == 36_000 {
                back = Some((i - 28) / 2);
                break;
            }
        }
        assert!(back.is_some_and(|s| s <= 120), "{back:?} {last}");
    }

    /// 码率的 1.15 倍发出去，线路过得了 `cap_kbps`，自己再丢 `loss`。
    fn lossy_report(rc: &mut RateController, t: Instant, cap_kbps: u32, loss: f64) {
        let sent = f64::from(rc.current_kbps()) * 1.15;
        let got = sent.min(f64::from(cap_kbps)) * (1.0 - loss);
        let packets = |kbps: f64| (kbps * 500.0 / 9_600.0).round() as u32;
        rc.on_report(t, packets(got), packets(sent - got), 0, got as u32, PACE);
    }

    #[test]
    fn clustered_random_loss_on_a_wide_link_does_not_spiral_down() {
        // 平均约 5%，成串：多数报告只丢一点，每隔几个来一次 12% 到 25%
        const LOSS: [f64; 12] = [0.01, 0.18, 0.02, 0.0, 0.12, 0.03, 0.01, 0.22, 0.0, 0.02, 0.01, 0.03];
        let start = Instant::now();
        let mut rc = RateController::new(12_000, start);
        let mut low = u32::MAX;
        for i in 0..360usize {
            lossy_report(&mut rc, start + Duration::from_millis(500) * i as u32, 100_000, LOSS[i % LOSS.len()]);
            low = low.min(rc.current_kbps());
        }
        assert!(low >= 4_500, "{low}");
        assert!(rc.current_kbps() >= 7_000, "{}", rc.current_kbps());
        // 这时线路真的变窄，照样很快降下来
        for i in 360..366u32 {
            lossy_report(&mut rc, start + Duration::from_millis(500) * i, 3_000, 0.03);
        }
        assert!(rc.current_kbps() <= 3_000, "{}", rc.current_kbps());
    }

    #[test]
    fn retrying_a_narrow_link_after_a_still_desktop_backs_off() {
        // 5 Mbps 的线路，没有底噪。每次静止 5 分钟后滚动 10 秒
        let mut l = Link::new(24_000, 5_000, 30.0);
        l.run(5_000, 1.0, 0.0);
        let mut peaks = Vec::new();
        for _ in 0..8 {
            l.run(300_000, 0.0, 0.0);
            peaks.push(l.rc.current_kbps());
            let from = l.log.len();
            l.run(10_000, 1.0, 120.0);
            assert!(l.log[from + 4..].iter().all(|x| x.0 <= 5_500), "{:?}", &l.log[from..]);
        }
        let tries = peaks.iter().filter(|&&p| p > 5_500).count();
        assert!((1..=4).contains(&tries), "{peaks:?}");
    }

    #[test]
    fn a_short_interruption_does_not_become_a_capacity_estimate() {
        let t = Instant::now();
        let mut rc = RateController::new(12_000, t);
        assert_eq!(rc.on_interruption(t + Duration::from_secs(10)), Some(RateChange::BurstDecrease));
        assert_eq!(rc.on_interruption(t + Duration::from_millis(10_500)), None);
        assert_eq!((rc.current_kbps(), rc.capacity_kbps()), (10_200, None));
        for i in 0..14 {
            rc.on_report(t + Duration::from_millis(11_000 + 500 * i), 600, 0, 0, 11_000, 36_000);
        }
        assert_eq!(rc.current_kbps(), 12_000);
    }

    /// 一条有缓冲的线路：桌面平时不动，隔一阵突然大变。每步 5 ms，每 500 ms 报告一次。
    struct Link {
        cap_kbps: u32,
        /// 线路缓冲，装满就丢
        buffer_ms: f64,
        queue: f64,
        backlog: f64,
        now: Instant,
        step: u32,
        got: f64,
        lost: f64,
        rc: RateController,
        /// 每个报告后的码率，和这个周期的丢包率
        log: Vec<(u32, f64)>,
    }

    impl Link {
        fn new(ceiling: u32, cap_kbps: u32, buffer_ms: f64) -> Self {
            let now = Instant::now();
            Self { cap_kbps, buffer_ms, queue: 0.0, backlog: 0.0, now, step: 0, got: 0.0, lost: 0.0,
                   rc: RateController::new(ceiling, now), log: Vec::new() }
        }

        /// 跑 `ms` 毫秒，画面用掉码率的 `share`（1 是满载，冗余另算）。`key` 是开头关键帧抵几毫秒的码率。
        fn run(&mut self, ms: u32, share: f64, key: f64) {
            self.backlog += f64::from(self.rc.current_kbps()) * key;
            for _ in 0..ms / 5 {
                self.now += Duration::from_millis(5);
                self.step += 1;
                self.backlog += (f64::from(self.rc.current_kbps()) * share * 1.15).max(120.0) * 5.0;
                let base = (self.rc.current_kbps() * 3).clamp(30_000, 60_000);
                let pace = self.rc.pacing_kbps().map_or(base, |p| base.min(p)).max((f64::from(self.rc.current_kbps()) * share * 1.3) as u32);
                let sent = self.backlog.min(f64::from(pace) * 5.0);
                self.backlog -= sent;
                self.queue = (self.queue - f64::from(self.cap_kbps) * 5.0).max(0.0) + sent;
                let over = (self.queue - f64::from(self.cap_kbps) * self.buffer_ms).max(0.0);
                self.queue -= over;
                self.lost += over;
                self.got += sent - over;
                if self.step % 100 == 0 {
                    let pkts = |bits: f64| (bits / 9_600.0).round() as u32;
                    let loss = self.lost / (self.lost + self.got).max(1.0);
                    self.rc.on_report(self.now, pkts(self.got), pkts(self.lost), 0, (self.got / 500.0) as u32, pace);
                    self.log.push((self.rc.current_kbps(), loss));
                    self.got = 0.0;
                    self.lost = 0.0;
                }
            }
        }
    }

    /// 平时不动，每 40 秒切一次窗口：满载 300 ms，开头是一张大关键帧。返回这段时间的平均码率。
    fn switch_windows(l: &mut Link, times: u32) -> u32 {
        let from = l.log.len();
        for _ in 0..times {
            l.run(300, 1.0, 120.0);
            l.run(39_700, 0.0, 0.0);
        }
        let log = &l.log[from..];
        (log.iter().map(|x| u64::from(x.0)).sum::<u64>() / log.len() as u64) as u32
    }

    #[test]
    fn switching_windows_on_a_wide_enough_link_keeps_the_quality() {
        for cap in [30_000, 35_000, 45_000] {
            let mut l = Link::new(24_000, cap, 15.0);
            l.run(5_000, 0.0, 0.0);
            let average = switch_windows(&mut l, 6);
            assert!(average > 22_000, "{cap}: {average}");
            assert!(l.log.iter().all(|x| x.0 >= 16_000), "{cap}: {:?}", l.log);
            assert_eq!(l.rc.current_kbps(), 24_000);
            assert!(!l.rc.bandwidth_limited(l.now));
        }
    }

    #[test]
    fn switching_windows_on_a_link_that_is_too_narrow_learns_the_limit() {
        let mut l = Link::new(24_000, 20_000, 30.0);
        l.run(5_000, 0.0, 0.0);
        switch_windows(&mut l, 8);
        let bad = l.log.iter().filter(|x| x.1 >= HEAVY_LOSS).count();
        assert!(bad <= 3, "{bad}");
    }

    #[test]
    fn scrolling_from_a_still_picture_finds_a_narrow_link_within_a_second() {
        for cap in [5_000, 10_000, 15_000, 20_000] {
            let mut l = Link::new(24_000, cap, 30.0);
            l.run(5_000, 0.0, 0.0);
            let from = l.log.len();
            l.run(60_000, 1.0, 120.0);
            let log = &l.log[from..];
            // 第三个报告起不再大量丢包，之后也不来回试
            assert!(log[2..].iter().all(|x| x.1 < CONGESTED_LOSS), "{cap}: {log:?}");
            assert!(log.iter().filter(|x| x.1 >= CLEAN_LOSS).count() <= 4, "{cap}: {log:?}");
        }
    }

    #[test]
    fn cut_after_a_burst_is_restored_while_the_picture_stays_still() {
        let t = Instant::now();
        let mut rc = RateController::new(24_000, t);
        rc.on_report(t, 7, 0, 0, 120, PACE);
        let t = t + Duration::from_millis(500);
        // 收到 16 Mbps、丢 18%：那半秒的平均值不是线路上限
        assert_eq!(rc.on_report(t, 820, 180, 0, 16_000, PACE), Some(RateChange::BurstDecrease));
        assert_eq!(rc.capacity_kbps(), None);
        assert_eq!(rc.current_kbps(), 19_680);
        // 恢复一档后又丢包：退回去，30 秒内不再试
        let still = |rc: &mut RateController, from: Instant, secs: u64| {
            for i in 1..=secs * 2 {
                rc.on_report(from + Duration::from_millis(500 * i), 7, 0, 0, 120, PACE);
            }
        };
        still(&mut rc, t, 5);
        assert_eq!(rc.current_kbps(), 19_680);
        still(&mut rc, t + Duration::from_secs(5), 1);
        assert_eq!(rc.current_kbps(), 24_000);
        let t = t + Duration::from_secs(7);
        assert_eq!(rc.on_report(t, 960, 40, 0, 12_000, PACE), Some(RateChange::Decrease));
        assert_eq!(rc.current_kbps(), 19_680);
        still(&mut rc, t, 29);
        assert_eq!(rc.current_kbps(), 19_680);
        still(&mut rc, t + Duration::from_secs(29), 3);
        assert_eq!(rc.current_kbps(), 24_000);
    }

    #[test]
    fn repairs_from_a_still_picture_cut_a_little_and_are_undone() {
        let t = Instant::now();
        let mut rc = RateController::new(24_000, t);
        rc.on_report(t, 600, 0, 0, 13_000, PACE);
        let mut now = t + Duration::from_secs(60);
        rc.on_report(now, 7, 0, 0, 120, PACE);
        assert_eq!(rc.back_off_for_repairs(23, 3_200, t, now), Some(18_000));
        for _ in 0..24 {
            now += Duration::from_millis(500);
            rc.on_report(now, 7, 0, 0, 120, PACE);
        }
        assert_eq!(rc.current_kbps(), 24_000);
    }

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
    fn climbs_faster_once_the_link_proves_better_than_remembered() {
        let mut now = Instant::now();
        let mut rc = RateController::new(48_000, now);
        for _ in 0..40 {
            let (got, lost, rx) = link(rc.current_kbps(), 10_000);
            rc.on_report(now, got, lost, 0, rx, PACE);
            now += Duration::from_millis(500);
        }
        assert!(rc.current_kbps() < 9_000);
        // 限速解除
        let from = now;
        while rc.current_kbps() < 48_000 {
            let (got, lost, rx) = link(rc.current_kbps(), 1_000_000);
            rc.on_report(now, got, lost, 0, rx, PACE);
            now += Duration::from_millis(500);
            assert!(now - from < Duration::from_secs(80), "{} kbps", rc.current_kbps());
        }
    }

    #[test]
    fn queueing_measures_the_link_only_when_we_fill_it() {
        let now = Instant::now();
        let sec = Duration::from_secs(1);
        // 静止桌面，别人的流量在排队：不动
        let mut rc = RateController::new(48_000, now);
        assert_eq!(rc.on_queue(now, 600, 500, true), None);
        assert_eq!(rc.on_queue(now, 0, 40_000, true), None);
        // 48 Mbps 发往 10 Mbps 的线路：一次降到位，并记下容量
        assert_eq!(rc.on_queue(now, 10_000, 45_000, true), Some(RateChange::Decrease));
        assert_eq!((rc.current_kbps(), rc.capacity_kbps()), (share_of(10_000), Some(10_000)));
        // 刚降过，先等它生效
        assert_eq!(rc.on_queue(now + sec / 2, 10_000, 45_000, true), None);
        assert_eq!(rc.on_queue(now + sec, 100, 45_000, true), Some(RateChange::Decrease));
        assert_eq!(rc.current_kbps(), MIN_BITRATE_KBPS);
    }

    /// 靠排队发现的拥塞可以一个包都没丢：之前的稳定时间不能抵掉恢复前要等的时间。
    #[test]
    fn time_spent_calm_before_queueing_does_not_shorten_the_wait() {
        let mut now = Instant::now();
        let mut rc = RateController::new(24_000, now);
        let step = Duration::from_millis(500);
        for _ in 0..140 {
            now += step;
            rc.on_report(now, 40, 0, 0, 500, PACE);
        }
        assert_eq!(rc.on_queue(now, 16_000, 24_000, true), Some(RateChange::Decrease));
        let (cut, low) = (now, rc.current_kbps());
        while rc.current_kbps() == low {
            now += step;
            rc.on_report(now, 40, 0, 0, 500, PACE);
            assert!(now - cut < LIMIT_RETRY_AFTER * 2, "一直没有恢复");
        }
        assert!(now - cut >= LIMIT_RETRY_AFTER, "{:?} 就恢复了", now - cut);
    }

    #[test]
    fn a_single_queued_burst_is_undone_when_the_link_is_calm() {
        let mut now = Instant::now();
        let mut rc = RateController::new(48_000, now);
        assert_eq!(rc.on_queue(now, 20_000, 40_000, false), Some(RateChange::BurstDecrease));
        assert_eq!(rc.capacity_kbps(), None);
        for _ in 0..80 {
            now += Duration::from_millis(500);
            rc.on_report(now, 40, 0, 0, 500, PACE);
        }
        assert_eq!(rc.current_kbps(), 48_000);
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
    fn low_payload_after_a_cut_recovers_slowly_without_suggesting_a_lower_resolution() {
        let mut t = Instant::now();
        let mut rc = RateController::new(24_000, t);
        assert_eq!(rc.on_report(t, 600, 400, 0, 16_000, PACE), Some(RateChange::Decrease));
        let low = rc.current_kbps();
        assert!(low < 14_400);
        // 每帧一个小包的空闲桌面。先不动，干净够久了再一步一步加
        let cut = t;
        let mut last = low;
        for _ in 0..600 {
            t += Duration::from_millis(500);
            let change = rc.on_report(t, 30, 0, 0, 120, PACE);
            assert!(rc.current_kbps() <= last + last / 4);
            assert_eq!(change.is_some(), rc.current_kbps() > last);
            if t.duration_since(cut) < LIMIT_RETRY_AFTER {
                assert_eq!(rc.current_kbps(), low);
            }
            last = rc.current_kbps();
            assert!(!rc.bandwidth_limited(t));
        }
        assert_eq!(last, 24_000);
        // 恢复滚动，真实画面占满预算后恢复到用户选择的档位。
        for _ in 0..120 {
            t += Duration::from_millis(500);
            let (got, lost, rx) = link(rc.current_kbps(), 45_000);
            rc.on_report(t, got, lost, 0, rx, PACE);
            assert!(!rc.bandwidth_limited(t));
        }
        assert_eq!(rc.current_kbps(), 24_000);
    }

    #[test]
    fn sparse_burst_losses_do_not_count_as_repeated_saturation() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        for i in 0..5 {
            let t = start + LIMITED_SETTLE + DECREASE_HOLD * i;
            assert_eq!(rc.on_report(t, 27, 3, 0, 110, PACE), None);
            assert_eq!(rc.current_kbps(), 24_000);
            assert!(!rc.bandwidth_limited(t));
        }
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
    fn sparse_desktop_loss_does_not_set_the_capacity_or_disable_repair() {
        let now = Instant::now();
        let mut rc = RateController::new(16_213, now);
        // A low-motion 1440p60 session: the next 120 KB refresh used to
        // take longer than the entire send queue deadline after this report.
        let change = rc.on_report(now, 22, 8, 0, 324, 30_720);
        assert_eq!(change, None);
        assert_eq!(rc.current_kbps(), 16_213);
        assert_eq!(rc.capacity_kbps(), None);
        assert_eq!(rc.pace_cap_kbps(), None);
        assert!(!rc.suspend_rtx());
        assert!((rc.last_loss() - 8. / 30.).abs() < 1e-9);
        rc.on_report(now + Duration::from_secs(3), 0, 30, 0, 0, 24_576);
        assert_eq!(rc.capacity_kbps(), None);
    }

    #[test]
    fn startup_uses_clean_feedback_and_respects_the_selected_quality() {
        let now = Instant::now();
        let mut rc = RateController::new(24_000, now);
        rc.start_ramp(3_200, now);
        assert_eq!(rc.current_kbps(), 3_200);
        for (i, next) in [4_800, 7_200, 10_800, 16_200, 24_000].into_iter().enumerate() {
            let t = now + Duration::from_millis(500 * (1 + i as u64));
            let (got, lost, rx) = link(rc.current_kbps(), 45_000);
            assert_eq!(rc.on_report(t, got, lost, 0, rx, PACE), Some(RateChange::Increase));
            assert_eq!(rc.current_kbps(), next);
            assert_eq!(rc.advance_ramp(t, false), None);
        }
        assert!(!rc.bandwidth_limited(now + Duration::from_secs(31)));
        rc.set_ceiling(2_000, now);
        rc.start_ramp(3_200, now);
        assert_eq!(rc.current_kbps(), 2_000);
        assert_eq!(rc.advance_ramp(now + Duration::from_secs(2), false), None);
    }

    #[test]
    fn idle_reports_do_not_prove_capacity_or_signal_a_bandwidth_limit() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        rc.start_ramp(3_200, start);
        let mut t = start;
        for _ in 0..120 {
            t += Duration::from_millis(500);
            rc.on_report(t, 48, 0, 0, 780, 4_800);
            assert_eq!(rc.advance_ramp(t, false), None);
        }
        assert_eq!(rc.current_kbps(), 7_200);
        assert_eq!(rc.capacity_kbps(), None);
        assert!(!rc.bandwidth_limited(t));
        // 开始滚动后有了可信的较大流量，快速恢复探测，不必等 5 秒。
        t += Duration::from_millis(500);
        assert_eq!(rc.on_report(t, 220, 1, 0, 3_843, 5_573), Some(RateChange::Increase));
        assert_eq!(rc.current_kbps(), 10_800);
    }

    #[test]
    fn motion_at_the_ceiling_can_back_off_once_before_the_next_report() {
        let t = Instant::now();
        let mut rc = RateController::new(24_000, t);
        let now = t + Duration::from_secs(5);
        rc.on_report(now, 600, 5, 0, 11_850, 14_200);
        assert_eq!(rc.back_off_for_repairs(7, 3_200, t, now), None);
        assert_eq!(rc.back_off_for_repairs(23, 3_200, t, now), Some(9_480));
        assert_eq!(rc.back_off_for_repairs(42, 3_200, t, now + Duration::from_millis(100)), None);
        assert_eq!(rc.capacity_kbps(), None);
        // 只移动指针时，一次小流量报告不能作为大幅降速的依据。
        rc.set_ceiling(24_000, now);
        rc.on_report(now, 50, 0, 0, 780, 4_800);
        assert_eq!(rc.back_off_for_repairs(23, 3_200, t, now), None);
    }

    #[test]
    fn burst_of_repairs_ends_a_busy_ramp_before_the_next_report() {
        let mut t = Instant::now();
        let start = t;
        let mut rc = RateController::new(24_000, t);
        rc.start_ramp(3_200, t);
        for rx in [3_700, 4_600, 6_800] {
            t += Duration::from_millis(500);
            assert_eq!(rc.on_report(t, 300, 2, 0, rx, PACE), Some(RateChange::Increase));
        }
        assert_eq!(rc.current_kbps(), 10_800);
        assert_eq!(rc.back_off_for_repairs(7, 3_200, start, t), None);
        t += Duration::from_millis(100);
        assert_eq!(rc.back_off_for_repairs(11, 3_200, start, t), Some(5_440));
        assert_eq!(rc.capacity_kbps(), None);
        assert_eq!(rc.back_off_for_repairs(40, 3_200, start, t), None);
        assert_eq!(rc.advance_ramp(t + Duration::from_secs(2), false), None);
        rc.set_ceiling(24_000, t);
        rc.start_ramp(3_200, t);
        t += Duration::from_millis(500);
        rc.on_report(t, 44, 0, 0, 450, PACE);
        assert_eq!(rc.back_off_for_repairs(9, 3_200, start, t), None);
        assert_eq!(rc.current_kbps(), 4_800);
    }

    #[test]
    fn refresh_repairs_do_not_cut_the_rate_twice() {
        let t = Instant::now();
        let mut rc = RateController::new(24_000, t);
        rc.on_report(t, 740, 9, 0, 13_666, PACE);
        assert_eq!(rc.prepare_refresh(3_200, false, t), Some(6_833));
        // 2% 随机丢包，HEVC 刷新后第 332 ms 补发 11 片，后续仍能恢复原画质。
        assert_eq!(rc.back_off_for_repairs(11, 3_200, t, t + Duration::from_millis(332)), None);
        assert_eq!(rc.on_report(t + Duration::from_millis(500), 350, 5, 0, 6_070, PACE),
                   Some(RateChange::Increase));
        assert_eq!(rc.current_kbps(), 10_249);
        assert_eq!(rc.back_off_for_repairs(8, 3_200, t, t + Duration::from_millis(550)), None);
        assert_eq!(rc.back_off_for_repairs(10, 3_200, t, t + Duration::from_millis(700)), Some(4_856));

        let mut rc = RateController::new(24_000, t);
        rc.on_report(t, 740, 0, 0, 13_666, PACE);
        rc.prepare_refresh(3_200, false, t);
        assert_eq!(rc.on_report(t + Duration::from_millis(300), 200, 100, 0, 4_500, PACE),
                   Some(RateChange::Decrease));
        assert_eq!(rc.current_kbps(), 3_150);
    }

    #[test]
    fn startup_fallback_does_not_undo_a_congestion_cut() {
        let mut t = Instant::now();
        let mut rc = RateController::new(24_000, t);
        rc.start_ramp(3_200, t);
        t += Duration::from_millis(500);
        assert_eq!(rc.advance_ramp(t, false), None);
        t += Duration::from_secs(1);
        assert_eq!(rc.advance_ramp(t, false), Some(4_800));
        t += Duration::from_millis(500);
        assert_eq!(rc.on_report(t, 200, 100, 0, 3_000, 7_200), Some(RateChange::Decrease));
        assert_eq!(rc.current_kbps(), 2_100);
        assert_eq!(rc.advance_ramp(t + Duration::from_secs(2), false), None);
        rc.set_ceiling(48_000, t);
        rc.start_ramp(3_200, t);
        assert_eq!(rc.current_kbps(), 2_100);
        assert_eq!(rc.prepare_refresh(3_200, true, t), None);
    }

    #[test]
    fn recovery_uses_headroom_and_stops_probing_if_the_queue_builds_up() {
        let mut t = Instant::now();
        let mut rc = RateController::new(24_000, t);
        rc.on_report(t, 500, 0, 0, 9_600, PACE);
        assert_eq!(rc.prepare_refresh(3_200, false, t), Some(4_800));
        assert_eq!(rc.capacity_kbps(), None);
        for _ in 0..2 {
            t += Duration::from_millis(500);
            rc.on_report(t, 500, 0, 0, 9_600, PACE);
        }
        assert_eq!(rc.current_kbps(), 10_800);
        assert_eq!(rc.prepare_refresh(3_200, true, t), Some(4_800));
        assert_eq!(rc.pace_cap_kbps(), Some(7_200));
        assert_eq!(rc.prepare_refresh(3_200, true, t), None);
        assert_eq!(rc.advance_ramp(t + Duration::from_secs(2), false), None);
    }

    #[test]
    fn quiet_desktop_can_resume_after_a_temporary_refresh_backoff() {
        let t = Instant::now();
        let mut rc = RateController::new(24_000, t);
        assert_eq!(rc.prepare_refresh(3_200, false, t), Some(3_200));
        let t = t + Duration::from_millis(500);
        assert_eq!(rc.on_report(t, 250, 0, 0, 4_000, 4_800), Some(RateChange::Increase));
        assert_eq!(rc.prepare_refresh(3_200, true, t), Some(3_200));
        assert_eq!(rc.pace_cap_kbps(), Some(4_800));
        // 新请求应推迟试探。无反馈、样本太少或丢包仍多时也不能提速。
        assert_eq!(rc.prepare_refresh(3_200, false, t + Duration::from_secs(3)), None);
        assert_eq!(rc.on_report(t + INCREASE_AFTER, 60, 0, 0, 800, 4_800), None);
        let t = t + Duration::from_secs(10);
        assert_eq!(rc.advance_ramp(t, false), None);
        assert_eq!(rc.on_report(t, 10, 0, 0, 160, 4_800), None);
        assert_eq!(rc.on_report(t, 58, 2, 0, 800, 4_800), None);
        assert_eq!(rc.on_report(t, 60, 0, 0, 800, 4_800), Some(RateChange::Increase));
        assert_eq!(rc.pace_cap_kbps(), None);
        assert_eq!(rc.current_kbps(), 4_800);
        for i in 1..=4 {
            rc.on_report(t + Duration::from_millis(500 * i), 60, 0, 0, 800, 4_800);
        }
        assert_eq!(rc.current_kbps(), 7_200);
    }

    #[test]
    fn switching_profile_during_a_burst_does_not_jump_to_the_new_ceiling() {
        let t = Instant::now();
        let mut rc = RateController::new(24_000, t);
        rc.prepare_refresh(3_200, false, t);
        let t = t + Duration::from_millis(500);
        rc.on_report(t, 250, 0, 0, 4_000, 4_800);
        rc.prepare_refresh(3_200, true, t);
        rc.set_ceiling(36_000, t);
        rc.start_ramp(3_200, t);
        assert_eq!(rc.current_kbps(), 3_200);
        assert_eq!(rc.pace_cap_kbps(), Some(4_800));
        assert_eq!(rc.advance_ramp(t + Duration::from_secs(2), false), None);
        assert_eq!(rc.on_report(t + INCREASE_AFTER, 60, 0, 0, 800, 4_800), Some(RateChange::Increase));
        assert_eq!(rc.current_kbps(), 4_800);
    }

    #[test]
    fn loss_during_refresh_does_not_restore_a_higher_pre_probe_bitrate() {
        let t = Instant::now();
        let mut rc = RateController::new(24_000, t);
        rc.on_report(t, 200, 24, 0, 3_200, 16_000);
        // 突发限速已过期。连续满载 5 秒，触发常规的 10% 加档。
        let t = t + CAPACITY_EXPIRY;
        rc.on_report(t, 800, 0, 0, 16_000, PACE);
        let t = t + INCREASE_AFTER;
        assert_eq!(rc.on_report(t, 800, 0, 0, 16_000, PACE), Some(RateChange::Increase));
        assert_eq!(rc.prepare_refresh(3_200, false, t), Some(8_000));
        assert_eq!(rc.on_report(t + Duration::from_millis(500), 97, 3, 0, 1_600, PACE), None);
        assert_eq!(rc.current_kbps(), 8_000);
    }

    #[test]
    fn measured_congestion_cancels_temporary_refresh_backoff() {
        let t = Instant::now();
        let mut rc = RateController::new(24_000, t);
        rc.prepare_refresh(3_200, false, t);
        let t = t + Duration::from_millis(500);
        rc.on_report(t, 250, 0, 0, 4_000, PACE);
        rc.prepare_refresh(3_200, true, t);
        let t = t + DECREASE_HOLD;
        assert_eq!(rc.on_report(t, 200, 100, 0, 2_400, 4_800), Some(RateChange::Decrease));
        let low = rc.current_kbps();
        assert_eq!(rc.capacity_kbps(), Some(2_400));
        assert_eq!(rc.on_report(t + INCREASE_AFTER * 2, 60, 0, 0, 800, 4_800), None);
        assert_eq!(rc.current_kbps(), low);
    }

    #[test]
    fn a_saturated_narrow_link_still_backs_off_immediately() {
        let now = Instant::now();
        let mut rc = RateController::new(24_000, now);
        let (got, lost, rx) = link(24_000, 5_000);
        assert_eq!(rc.on_report(now, got, lost, 0, rx, PACE), Some(RateChange::Decrease));
        assert_eq!(rc.capacity_kbps(), Some(5_000));
        assert_eq!(rc.current_kbps(), 3_500);
        assert!(rc.suspend_rtx());
        rc.on_report(now + Duration::from_millis(500), 12, 0, 0, 150, 4_750);
        assert!(!rc.suspend_rtx());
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
        // 40% 丢包：之前就有零星丢包，第二个报告还这样才降，一次降到线路容量的 70%
        let now = start + Duration::from_secs(20);
        assert_eq!(rc.on_report(now, 600, 400, 0, 16_000, PACE), None);
        let now = now + Duration::from_millis(500);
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

    /// 满载的 24 Mbps 上跑 20 个报告，1000 个包依次丢 `losses` 里的数。返回控制器和下一个报告的时间。
    fn after_reports(losses: &[u32]) -> (RateController, Instant) {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        for i in 0..20u32 {
            let lost = losses[i as usize % losses.len()];
            rc.on_report(start + Duration::from_millis(500) * i, 1_000 - lost, lost, 0, 22_000, PACE);
        }
        assert_eq!((rc.current_kbps(), rc.capacity_kbps()), (24_000, None));
        (rc, start + Duration::from_secs(10))
    }

    #[test]
    fn scattered_loss_link_needs_two_heavy_reports_in_a_row() {
        let (mut rc, t) = after_reports(&[10, 20, 30]);
        assert_eq!(rc.on_report(t, 850, 150, 0, 19_000, PACE), None);
        assert_eq!((rc.current_kbps(), rc.capacity_kbps()), (24_000, None));
        assert_eq!(rc.on_report(t + Duration::from_millis(500), 850, 150, 0, 19_000, PACE), Some(RateChange::Decrease));
        assert!(rc.current_kbps() < 24_000);
    }

    #[test]
    fn scattered_loss_link_drops_at_once_when_swamped() {
        let (mut rc, t) = after_reports(&[10, 20, 30]);
        assert_eq!(rc.on_report(t, 400, 600, 0, 10_000, PACE), Some(RateChange::Decrease));
        assert!(rc.current_kbps() < 24_000);
    }

    #[test]
    fn clean_link_drops_on_the_first_heavy_report() {
        let (mut rc, t) = after_reports(&[0]);
        assert_eq!(rc.on_report(t, 850, 150, 0, 19_000, PACE), Some(RateChange::Decrease));
        assert!(rc.current_kbps() < 24_000);
    }

    #[test]
    fn separated_heavy_reports_on_a_scattered_loss_link_do_not_cut() {
        let (mut rc, t) = after_reports(&[10, 20, 30]);
        for i in 0..20u32 {
            let lost = if i % 2 == 0 { 150 } else { 10 };
            rc.on_report(t + Duration::from_millis(500) * i, 1_000 - lost, lost, 0, 19_000, PACE);
        }
        assert_eq!((rc.current_kbps(), rc.capacity_kbps()), (24_000, None));
    }

    #[test]
    fn noisy_link_cuts_on_the_second_heavy_report() {
        let start = Instant::now();
        let mut rc = RateController::new(24_000, start);
        for i in 0..20u32 {
            idle_report(&mut rc, start + Duration::from_millis(500) * i, 3);
        }
        let t = start + Duration::from_secs(10);
        assert_eq!(rc.on_report(t, 700, 300, 0, 17_000, PACE), None);
        assert_eq!(rc.on_report(t + Duration::from_millis(500), 700, 300, 0, 17_000, PACE), Some(RateChange::Decrease));
    }

    #[test]
    fn repair_stays_suspended_while_a_clean_link_keeps_losing_heavily() {
        let (mut rc, t) = after_reports(&[0]);
        assert_eq!(rc.on_report(t, 600, 400, 0, 14_000, PACE), Some(RateChange::Decrease));
        assert!(rc.suspend_rtx());
        rc.on_report(t + Duration::from_millis(500), 600, 400, 0, 14_000, PACE);
        assert!(rc.suspend_rtx());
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
