//! 主机端 QUIC 会话状态机：握手、启停流、动态切档/切屏、自恢复、统计与 NACK 重传。

use tokio_util::task::AbortOnDropHandle;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use stream_proto::{
    AudioPacket, Capabilities, Codec, ControlMessage, Datagram, FrameSendCache, InputEvent,
    VideoProfile,
    clock::MonotonicClock,
    control::{PROTOCOL_VERSION, read_control, write_control},
    datagram::{ClockPong, VIDEO_HEADER_LEN},
    fec::packetize_bytes,
    input::{INPUT_EVENT_LEN, STREAM_TAG_INPUT},
    loop_watch::LoopWatch,
    quic::is_local_ip,
    LatencyMode,
};
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{
    CaptureApi, CaptureConfig, CaptureMode, CaptureSource, CursorUpdate, InputInjector,
    FrameGate, InputTarget, PipelineEvent, VideoPipeline, VideoPipelineFactory,
    gate::{InterruptionWatch, QueueMonitor},
    rate::{RateChange, RateController},
    redundancy::Redundancy,
    video_recovery::{VideoRecovery, wait_for_driver},
};

const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(2);
// QUIC keepalive can outlive the controller's session loop indefinitely.
const CONTROLLER_TIMEOUT: Duration = Duration::from_secs(10);
const LAYOUT_CHECK_INTERVAL: Duration = Duration::from_millis(300);
const LAYOUT_SETTLE_DELAY: Duration = Duration::from_secs(1);
const STALL_TIMEOUT: Duration = Duration::from_secs(3);
/// 丢包时重复发的声音包，每份隔这么久：隔开才不会和原包在同一阵里一起丢。控制端会等缺的包，再长就等不到了。
const AUDIO_COPY_GAP: Duration = Duration::from_millis(10);
/// 流畅模式的播放缓冲等得到更晚的，隔远些，一阵丢包不容易一起丢。
const AUDIO_COPY_GAP_SMOOTH: Duration = Duration::from_millis(40);
const STATS_INTERVAL: Duration = Duration::from_millis(500);
/// 检查心跳、卡住等的节拍
const CHECK_INTERVAL: Duration = Duration::from_millis(100);
const KEYFRAME_COOLDOWN: Duration = Duration::from_millis(100);
/// 两次强制关键帧相隔不到这么久，就算"连续请求"，冷却时间逐次加倍。
const KEYFRAME_STREAK_WINDOW: Duration = Duration::from_secs(3);

/// 强制关键帧的冷却时间：连续请求时逐次加倍（100 ms 到 1.6 秒）。
/// 关键帧很大，线路已经在丢包时连着发只会更堵（公网实测 4K 每秒十几个关键帧、60 Mbps、丢包 50%）。
fn keyframe_cooldown(streak: u32) -> Duration {
    KEYFRAME_COOLDOWN * (1u32 << streak.min(4))
}

/// 发送队列里排着超过这么久的量时，不再响应补发请求。
const RTX_MAX_BACKLOG: Duration = Duration::from_millis(50);
/// 公网的关键帧按约 125 ms 摊开发送。这个阶段允许少量补发越过积压，
/// 但不能在队列接近过期时继续补，或让持续的补发挤掉新画面。
const WAN_RTX_MAX_BACKLOG: Duration = Duration::from_millis(155);
const WAN_RTX_QUEUE_PACKETS: usize = 8;

/// 视频包在发送队列里等了这么久还没发出去就丢掉：画面已经过时了，控制端会要关键帧。
/// 线路突然变窄时（码率还没降下来），队列里一度积了 2 秒多的画面，全部发完画面就晚 2 秒。
const PACE_MAX_QUEUE_AGE: Duration = Duration::from_millis(250);
/// 能在编码前拦住新画面时（见 [`FrameGate`]）放宽到这么久。这时排着的只有闸门关上之前那一两帧，
/// 后面的都以它为参考：关键帧在窄线路上 250 ms 发不完，截断了只能重来一张，永远发不完整。
const GATED_MAX_QUEUE_AGE: Duration = Duration::from_millis(1500);
/// 有数据在排队时，隔这么久重新判断一次闸门。
const GATE_CHECK: Duration = Duration::from_millis(2);

/// 一次最多连发这么多字节。通常攒 10 ms 额度，定时器晚醒时最多补到 20 ms。
/// 线路很窄时（比如 10 Mbps）一口气发 64 KB 也会超过运营商限速的余量。
const PACE_BURST_BYTES: f64 = 384.0 * 1024.0;
// 队列从空闲转为积压时，避免用刚调高的速率给整段空闲时间补额度。
const IDLE_BURST: f64 = 64.0 * 1024.0;
const PACE_QUEUE_PACKETS: usize = 16_384;
const PACE_BURST_MIN_BYTES: f64 = 8.0 * 1024.0;
/// 限速至少这么高（字节每秒）。
///
/// 原来是 12 Mbps，“码率很低的档位也不会把普通帧拖慢”；但有了自动调码率之后，线路只有 10 Mbps 时
/// 关键帧照样按 12 Mbps 往外冲、次次被丢，码率一路降到底（本机模拟测试）。现在不会拖慢正常的帧是靠
/// 发送节奏不低于实际要发的量（见 [`pace_rate_limited`]）。
const PACE_MIN_RATE: u64 = 250_000;

/// 发送速率（字节每秒）：目标码率的 3 倍，限制在 30～60 Mbps 之间，但任何时候都不低于目标码率的 1.5 倍。
///
/// 最后这一条是公网实测补上的：4K 90 帧的目标码率是 72 Mbps，上限却卡在 60 Mbps，
/// 编码器正常出的数据都发不完，延迟每秒涨 100 多毫秒，40 秒涨到 4.5 秒。
/// 1.5 倍是给冗余包、包头和编码器的短时波动留的余量。
///
/// 限速只是为了把一个大帧摊开，不让瞬时速率冲垮线路，不能压住平均流量：
/// 最初设成码率的 1.25 倍，画面变化大时编码器输出超过它，数据在队列里越排越长，延迟涨到几秒。
/// 公网实测这条线路摊开发 50 Mbps 不丢包，瞬间 84 Mbps 会丢。
fn pace_rate_for(bitrate_kbps: u32) -> u64 {
    let bytes_per_sec = u64::from(bitrate_kbps) * 1000 / 8;
    (bytes_per_sec * 3).clamp(3_750_000, 7_500_000).max(bytes_per_sec * 3 / 2).max(PACE_MIN_RATE)
}

/// 同 [`pace_rate_for`]，但已经知道线路容量时不超过它（见 [`RateController::pace_cap_kbps`]）：
/// 线路只有 45 Mbps 时按 60 Mbps 摊开发，关键帧照样被丢。
///
/// 无论如何不低于新画面交给发送队列的速率（`input_bytes_per_sec`，含冗余包、不含重传）的 1.15 倍：
/// 编码器满画面变化时会比目标码率多出两成左右，节奏卡在码率的 1.1 倍时队列越排越长、包过期被丢，
/// 丢包又让码率继续往下降（本机测试里从 35 Mbps 一路降到 9 Mbps）。
fn pace_rate_limited(bitrate_kbps: u32, rate: &RateController, input_bytes_per_sec: f64, mode: LatencyMode) -> u64 {
    let base = match mode {
        // 流畅模式：控制端攒着几十毫秒，关键帧晚到一点也赶得上，所以摊得更开（码率 2 倍，至少 20 Mbps），
        // 瞬时速率低一些，线路窄时关键帧不容易被成片丢掉
        LatencyMode::Smooth => {
            let bytes_per_sec = u64::from(bitrate_kbps) * 1000 / 8;
            (bytes_per_sec * 2).clamp(2_500_000, 7_500_000).max(bytes_per_sec * 3 / 2)
        }
        _ => pace_rate_for(bitrate_kbps),
    };
    let capped = match rate.pacing_kbps() {
        Some(cap) => base.min(u64::from(cap) * 1000 / 8),
        None => base,
    };
    capped.max((input_bytes_per_sec * 1.15) as u64).max(PACE_MIN_RATE)
}

/// `local`（对端是内网地址）只是候选条件。无线网络、VPN 等还要看实测延迟、拥塞窗口和丢包。
fn may_drain(local: bool, rate: &RateController, mode: LatencyMode) -> bool {
    local && mode != LatencyMode::Smooth && rate.pace_cap_kbps().is_none()
        && rate.last_loss() < crate::rate::CLEAN_LOSS
}

/// 大帧已进队时，再等下一次 500 ms 的码率采样就晚了（队列 250 ms 过期）。
/// 只在短 RTT、无拥塞反馈时借用发送窗口，单帧重新判断。窗口只是上界，不把它当实测带宽。
fn drain_rate(base: u64, pending: u64, rtt: Duration, cwnd: u64, quic_pending: usize) -> u64 {
    if rtt.is_zero() || rtt > Duration::from_millis(5) || quic_pending > 128 * 1024 {
        return base;
    }
    // 目标用 16 ms 排空，大帧最多加速到基础节奏的 4 倍、240 Mbps，仍由 QUIC 拥塞控制。
    let window_rate = cwnd.saturating_mul(750_000) / (rtt.as_micros() as u64).max(1000);
    let demand = pending.saturating_mul(1000) / 16;
    demand.min(window_rate).min(base.saturating_mul(4)).min(30_000_000).max(base)
}

/// 定时器晚醒时，保留这次补回的额度直到消耗完。下一包只隔几微秒，
/// 若每包都重算上限，15.6 ms 补的额度会在第二包被截回 10 ms。
fn refill(tokens: f64, elapsed: Duration, per_sec: f64) -> f64 {
    let dt = elapsed.as_secs_f64();
    let burst = (per_sec * dt.clamp(0.010, 0.020)).clamp(PACE_BURST_MIN_BYTES, PACE_BURST_BYTES);
    let carry = tokens.min((per_sec * 0.020).clamp(PACE_BURST_MIN_BYTES, PACE_BURST_BYTES));
    (tokens + dt * per_sec).min(burst.max(carry))
}

/// 长时间空闲后一次花完积攒的额度，可能挤满公网的短时缓冲。
/// 只限制从空队列启动的额度。队列有数据时定时器晚醒仍保留补偿，避免降低吞吐。
fn idle_credit(per_sec: f64, smooth_bursts: bool) -> f64 {
    if !smooth_bursts {
        IDLE_BURST
    } else {
        (per_sec * 0.002).clamp(2_400., 8_192.)
    }
}

/// 公网桌面的一次刷新可能包含一个大关键帧和紧随其后的多个大预测帧。
/// 空闲时按 4.8 Mbps 起步，队列积压时按 125 ms 内发完的需求提速，
/// 持续运动时跟随实际输入量。既不突破已有上限，也不改变局域网的排空策略。
fn wan_pace(base: u64, pending: u64, input_bytes_per_sec: f64) -> u64 {
    let demand = pending.saturating_mul(1000) / 125;
    let sustained = (input_bytes_per_sec * 1.18) as u64;
    base.min(demand.max(sustained).max(600_000))
}

/// 放弃过的（编码器, 格式）：同一个编码器一种格式不行，另一种可能没问题。
type GivenUp = Vec<(String, Codec)>;

/// 这个进程里放弃过的编码器。GUI 常驻，下次连接直接跳过，不用再黑屏试三次（重启程序后重新试）。
static GIVEN_UP_ENCODERS: std::sync::Mutex<GivenUp> = std::sync::Mutex::new(Vec::new());

fn gave_up(given_up: &[(String, Codec)], id: &str, codec: Codec) -> bool {
    given_up.iter().any(|(e, c)| e == id && *c == codec)
}

/// 支持当前格式、还没放弃过的第一个编码器。
fn next_encoder(given_up: &[(String, Codec)], encoders: &[stream_proto::EncoderOption], codec: Codec) -> Option<String> {
    encoders.iter().find(|e| e.codecs.contains(&codec) && !gave_up(given_up, &e.id, codec)).map(|e| e.id.clone())
}

/// 同一个编码器连续这么多次启动后一帧都没出，就换下一个。
const DEAD_START_LIMIT: u32 = 3;

/// 管线里编码器之前的元素（名字由平台那边建管线时起）。
const CAPTURE_STAGES: [&str; 4] = ["capture", "convert", "convert2", "convert3"];

/// 错误是不是出在编码之前的采集环节（锁屏、切桌面、显示器没了之类）。这种错不能算到编码器头上。
/// 两种除外：下游打回来的流错误（编码器拒绝格式时由采集元素报出），以及采集和编码器不在同一块显卡上。
fn capture_fault(source: &str, message: &str) -> bool {
    CAPTURE_STAGES.contains(&source)
        && !message.contains("streaming stopped")
        && !message.contains("integrated GPU")
}

/// 同 [`capture_fault`]，看的是建管线失败时的错误链（里面的元素名写成 `(capture: …)`）。
fn capture_start_fault(err: &str) -> bool {
    CAPTURE_STAGES.iter().any(|s| err.contains(&format!("({s}: ")) && capture_fault(s, err))
}

/// 记一次“管线起来了但一帧没出就结束”。够次数时返回该换上的编码器（同样支持当前格式、还没放弃过的下一个）。
fn note_dead_start(
    dead_starts: &mut u32,
    running: &Option<String>,
    given_up: &mut GivenUp,
    encoders: &[stream_proto::EncoderOption],
    codec: Codec,
    factory: &dyn VideoPipelineFactory,
) -> Option<String> {
    *dead_starts += 1;
    if *dead_starts < DEAD_START_LIMIT {
        return None;
    }
    let current = running.as_ref()?;
    if !gave_up(given_up, current, codec) {
        given_up.push((current.clone(), codec));
    }
    let next = next_encoder(given_up, encoders, codec)?;
    *dead_starts = 0;
    if let Ok(mut all) = GIVEN_UP_ENCODERS.lock()
        && !gave_up(&all, current, codec)
    {
        all.push((current.clone(), codec));
    }
    diag::warn!("host: encoder {current} produced no frames after {DEAD_START_LIMIT} starts, switching to {next}");
    factory.encoder_gave_up(current);
    Some(next)
}

/// 交给发送队列的一个包：(进队时刻, 数据, 是否首发包)。首发包是视频包和冗余包，带序号，
/// 控制端按序号算丢包；重传的包不是。
type PacedPacket = (Instant, bytes::Bytes, bool);

/// 节拍器发数据报的出口：正式运行时是 QUIC 连接，测试里换成假的。
trait DatagramSink: Send + 'static {
    fn send(&self, packet: bytes::Bytes) -> Result<(), quinn::SendDatagramError>;
}

impl DatagramSink for quinn::Connection {
    fn send(&self, packet: bytes::Bytes) -> Result<(), quinn::SendDatagramError> {
        self.send_datagram(packet)
    }
}

/// 节拍器和会话循环共用的计数器。
#[derive(Clone, Default)]
struct PacerCounters {
    /// 交出去（或丢掉）的字节数，和进队的字节数一减就是正在排队的量
    sent_bytes: Arc<AtomicU64>,
    /// 上一个统计周期内的最长队列等待时间（微秒）。
    max_wait_us: Arc<AtomicU64>,
    /// 排太久丢掉的包
    stale_dropped: Arc<AtomicU64>,
    /// 主机自己丢掉的首发包（排太久的、超过连接允许大小的）：接收报告里的丢包要扣掉这部分
    stale_primary: Arc<AtomicU64>,
    /// 超过连接当前允许的数据报大小、没发出去的包
    too_large: Arc<AtomicU64>,
    /// 当前管线能在编码前拦住新画面，排队时限可以放宽
    gated: Arc<AtomicBool>,
    /// 有包因为太大被丢了：会话循环看到后补一个关键帧
    keyframe_needed: Arc<AtomicBool>,
}

/// 节拍器任务为什么结束。
enum PacerExit {
    /// 发送端全部丢弃了（会话结束）
    Closed,
    /// 连接断了、或者对端不收数据报：再发也没用，会话该结束了
    Failed(quinn::SendDatagramError),
}

struct PacerInput {
    primary: mpsc::Receiver<PacedPacket>,
    repairs: Option<mpsc::Receiver<PacedPacket>>,
    last_was_repair: bool,
}

impl PacerInput {
    async fn recv(&mut self) -> Option<PacedPacket> {
        let Some(repairs) = self.repairs.as_mut() else {
            return self.primary.recv().await;
        };
        // 两路共用一个令牌桶。补发可以插队，但连续补发之间优先发一个首发包。
        if self.last_was_repair && let Ok(packet) = self.primary.try_recv() {
            self.last_was_repair = false;
            return Some(packet);
        }
        tokio::select! {
            biased;
            Some(packet) = repairs.recv() => {
                self.last_was_repair = true;
                Some(packet)
            }
            Some(packet) = self.primary.recv() => {
                self.last_was_repair = false;
                Some(packet)
            }
            else => None,
        }
    }
}

/// 启动节拍器任务把视频数据报匀速发出去，返回发送端和任务句柄
/// （任务因发送失败结束时，会话循环据此结束会话）。
///
/// 一个 4K 关键帧有 2 MB、近两千个包。原来是一口气全部交给网络，瞬时速率远超家用宽带的上行，
/// 公网实测每个关键帧丢 6% 左右，控制端永远收不齐，画面卡死。平常的帧很小，在突发额度之内，不受影响；
/// 只有大帧会被摊到几十到几百毫秒里发完。
fn spawn_pacer<S: DatagramSink>(
    sink: S,
    rate: Arc<AtomicU64>,
    counters: PacerCounters,
    smooth_bursts: bool,
) -> (mpsc::Sender<PacedPacket>, mpsc::Sender<PacedPacket>, JoinHandle<PacerExit>) {
    let (tx, primary) = mpsc::channel(PACE_QUEUE_PACKETS);
    let (rtx, repairs) = if smooth_bursts {
        let (tx, rx) = mpsc::channel(WAN_RTX_QUEUE_PACKETS);
        (tx, Some(rx))
    } else {
        (tx.clone(), None)
    };
    let input = PacerInput { primary, repairs, last_was_repair: false };
    (tx, rtx, tokio::spawn(run_pacer(sink, input, rate, counters, smooth_bursts)))
}

async fn run_pacer<S: DatagramSink>(
    sink: S,
    mut rx: PacerInput,
    rate: Arc<AtomicU64>,
    counters: PacerCounters,
    smooth_bursts: bool,
) -> PacerExit {
    let initial = rate.load(Ordering::Relaxed).max(PACE_MIN_RATE) as f64;
    let mut tokens = refill(0.0, Duration::from_millis(10), initial).min(idle_credit(initial, smooth_bursts));
    let mut last = Instant::now();
    while let Some((queued_at, packet, primary)) = rx.recv().await {
        let waited = queued_at.elapsed();
        counters.max_wait_us.fetch_max(waited.as_micros() as u64, Ordering::Relaxed);
        let max_age = if counters.gated.load(Ordering::Relaxed) { GATED_MAX_QUEUE_AGE } else { PACE_MAX_QUEUE_AGE };
        if waited > max_age {
            // 不发也算“发过了”，排队量的统计才对得上
            counters.sent_bytes.fetch_add(packet.len() as u64, Ordering::Relaxed);
            counters.stale_dropped.fetch_add(1, Ordering::Relaxed);
            if primary {
                counters.stale_primary.fetch_add(1, Ordering::Relaxed);
            }
            continue;
        }
        let need = packet.len() as f64;
        loop {
            let per_sec = rate.load(Ordering::Relaxed).max(PACE_MIN_RATE) as f64;
            let now = Instant::now();
            tokens = refill(tokens, now.saturating_duration_since(last), per_sec);
            if queued_at > last && (smooth_bursts || per_sec > 12_500_000.) {
                tokens = tokens.min(idle_credit(per_sec, smooth_bursts));
            }
            last = now;
            if tokens >= need {
                break;
            }
            // 至少睡 1 毫秒：系统定时器的精度就这么高，睡得更短只是空转
            let wait = ((need - tokens) / per_sec).max(0.001);
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
        tokens -= need;
        let len = packet.len();
        counters.sent_bytes.fetch_add(len as u64, Ordering::Relaxed);
        stream_proto::courtesy::note_video_sent(len);
        match sink.send(packet) {
            Ok(()) => {}
            // 路径 MTU 变小了（或者包是按旧的大小切的）：丢掉这一个包接着发。
            // 以前遇到一次就退出整个任务，之后视频包一个都发不出去，会话却还在，控制端永远黑屏。
            // 下一帧会按连接新的允许大小切片；丢掉的这片让控制端补不齐，所以要一个关键帧
            Err(quinn::SendDatagramError::TooLarge) => {
                let n = counters.too_large.fetch_add(1, Ordering::Relaxed) + 1;
                if primary {
                    counters.stale_primary.fetch_add(1, Ordering::Relaxed);
                }
                counters.keyframe_needed.store(true, Ordering::Relaxed);
                if n.is_power_of_two() {
                    diag::warn!("host: datagram of {len} bytes exceeds connection limit, dropped ({n} so far)");
                }
            }
            Err(err) => {
                diag::warn!("host: video pacer stopped, sending datagram failed: {err}");
                return PacerExit::Failed(err);
            }
        }
    }
    PacerExit::Closed
}

/// 会话循环和闸门任务共用的状态。
struct GateControl {
    /// 当前管线的闸门；后端不支持时是 `None`
    gate: Mutex<Option<Arc<FrameGate>>>,
    monitor: Mutex<QueueMonitor>,
    kbps: AtomicU32,
    /// 刚有一帧交给了发送队列
    frame_queued: tokio::sync::Notify,
}

impl GateControl {
    fn new(kbps: u32) -> Self {
        Self {
            gate: Mutex::new(None),
            monitor: Mutex::new(QueueMonitor::new(Instant::now())),
            kbps: AtomicU32::new(kbps),
            frame_queued: tokio::sync::Notify::new(),
        }
    }

    fn monitor(&self) -> std::sync::MutexGuard<'_, QueueMonitor> {
        self.monitor.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn gate(&self) -> Option<Arc<FrameGate>> {
        self.gate.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn install(&self, gate: Option<Arc<FrameGate>>) {
        self.monitor().restart(Instant::now());
        *self.gate.lock().unwrap_or_else(|e| e.into_inner()) = gate;
    }
}

/// QUIC 缓冲里还没发出去的字节数。剩余空间里总是预留着一个数据报的开销，不扣掉就永远不是 0。
fn quic_queued(conn: &quinn::Connection) -> usize {
    stream_proto::quic::DATAGRAM_BUFFER_BYTES
        .saturating_sub(conn.datagram_send_buffer_space())
        .saturating_sub(size_of::<bytes::Bytes>())
}

/// 盯着积压和往返时间开关闸门。没有数据在排队时睡着，等下一帧。
async fn run_gate(conn: quinn::Connection, control: Arc<GateControl>, queued: Arc<AtomicU64>, sent: Arc<AtomicU64>) {
    let mut last = Instant::now();
    let mut idle = true;
    loop {
        if idle {
            tokio::select! {
                _ = conn.closed() => return,
                _ = control.frame_queued.notified() => {}
            }
            last = Instant::now();
        } else {
            tokio::time::sleep(GATE_CHECK).await;
            if conn.close_reason().is_some() {
                // 管线停掉时会自己放行，这里只是早一点
                if let Some(gate) = control.gate() {
                    gate.set_hold(false);
                }
                return;
            }
        }
        let Some(gate) = control.gate() else {
            idle = true;
            continue;
        };
        let now = Instant::now();
        let pacer = queued.load(Ordering::Relaxed).saturating_sub(sent.load(Ordering::Relaxed));
        let quic = quic_queued(&conn) as u64;
        let mut monitor = control.monitor();
        let hold = monitor.update(now, pacer, quic, control.kbps.load(Ordering::Relaxed), conn.rtt());
        if gate.set_hold(hold) {
            monitor.note_waiting(now, now.saturating_duration_since(last), quic > 0);
        }
        last = now;
        idle = !hold && pacer + quic == 0;
    }
}

fn note_interruption(watch: &mut InterruptionWatch, conn: &quinn::Connection, gate: &GateControl) {
    let stats = conn.stats();
    if let Some(silent) = watch.update(Instant::now(), stats.udp_rx.datagrams, stats.udp_tx.datagrams, conn.rtt()) {
        diag::log!("host: link was interrupted for about {} ms", silent.as_millis());
        // 中断期间攒下的排队也不算带宽不够
        gate.monitor().restart(Instant::now());
    }
}

/// 视频包负载的分片大小上限。
const MAX_VIDEO_PAYLOAD: usize = 1120;
/// 分片负载至少这么大（[`packetize_bytes`] 不会切得更小）。
const MIN_VIDEO_PAYLOAD: usize = 64;

/// 按连接当前允许的数据报大小算视频分片的负载大小：减掉包头，最多 [`MAX_VIDEO_PAYLOAD`]。
///
/// 以前是 `.clamp(256, 1120)`：连接只允许不到 284 字节时被抬到 256，切出来的每个包都超限（TooLarge），
/// 一个也发不出去。现在只设上限，不往上抬；连最小分片都放不下时返回 None，这一帧不发。
/// `max_datagram` 为 None（对端不收数据报）时按上限算，发送时会报错，节拍器退出、会话结束。
fn video_payload_size(max_datagram: Option<usize>) -> Option<usize> {
    let Some(max_dgram) = max_datagram else {
        return Some(MAX_VIDEO_PAYLOAD);
    };
    let payload = max_dgram.saturating_sub(VIDEO_HEADER_LEN).min(MAX_VIDEO_PAYLOAD);
    (payload >= MIN_VIDEO_PAYLOAD).then_some(payload)
}

fn next_keyframe_streak(streak: u32, last_forced_at: Option<Instant>) -> u32 {
    match last_forced_at {
        Some(at) if at.elapsed() < KEYFRAME_STREAK_WINDOW => streak + 1,
        _ => 0,
    }
}

#[derive(Clone)]
pub struct HostSessionConfig {
    pub source: CaptureSource,
    pub capture_api: CaptureApi,
    pub capture_mode: CaptureMode,
    pub default_monitor: i32,
    pub default_profile: VideoProfile,
    pub bitrate_override_kbps: Option<u32>,
    pub max_qp_override: Option<i32>,
    pub keyframe_interval_secs: u32,
    pub max_frames: Option<u64>,
    pub heartbeat_timeout: Duration,
    /// 从最后一次 StartStream / 心跳算起。包括未开流、主动停流和暂停等待恢复的阶段。
    pub controller_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub stall_timeout: Duration,
    pub layout_settle_delay: Duration,
    /// 只有服务托管的代理才可退出并由服务重新拉起。普通 GUI、CLI 为 None。
    pub video_restart_at: Option<Instant>,
    /// 把收到的键鼠事件（鼠标移动只计数）追加写到这个文件，用于排查按键问题。
    /// 会记录每一次按键，只在调试时打开。
    pub input_log: Option<std::path::PathBuf>,
    /// 是否允许本次会话协商剪贴板同步（仅已配对且桌面采集会话才应开启）。
    pub allow_clipboard: bool,
    /// 运行中动态校验当前对端是否仍允许使用剪贴板（例如取消配对后立即返回 false）。
    pub clipboard_allowed_check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl std::fmt::Debug for HostSessionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostSessionConfig")
            .field("source", &self.source)
            .field("default_monitor", &self.default_monitor)
            .field("default_profile", &self.default_profile)
            .field("allow_clipboard", &self.allow_clipboard)
            .field("has_clipboard_check", &self.clipboard_allowed_check.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for HostSessionConfig {
    fn default() -> Self {
        Self {
            source: CaptureSource::Desktop,
            capture_api: CaptureApi::Auto,
            capture_mode: CaptureMode::Event,
            default_monitor: -1,
            default_profile: VideoProfile::default(),
            bitrate_override_kbps: None,
            max_qp_override: None,
            keyframe_interval_secs: 0,
            max_frames: None,
            heartbeat_timeout: HEARTBEAT_TIMEOUT,
            controller_timeout: CONTROLLER_TIMEOUT,
            idle_timeout: None,
            stall_timeout: STALL_TIMEOUT,
            layout_settle_delay: LAYOUT_SETTLE_DELAY,
            video_restart_at: None,
            input_log: None,
            allow_clipboard: false,
            clipboard_allowed_check: None,
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct HostSessionSummary {
    #[serde(skip)]
    pub restart_for_video: bool,
    pub frames_sent: u64,
    pub rtx_packets_sent: u64,
    pub rebuild_count: u64,
    pub fell_back_to_dxgi: bool,
    pub keyframes_forced: u64,
    pub heartbeat_pauses: u64,
    /// 收到并注入的键鼠事件数
    pub input_events: u64,
    /// 单独下发给控制端的光标形状、位置与显隐更新数
    pub cursor_updates_sent: u64,
    /// 发出的音频帧数（每帧 10 ms）
    pub audio_packets_sent: u64,
    /// 会话循环处理一件事超过 100 毫秒的次数
    pub loop_blocked: u64,
    /// 会话循环超过 100 毫秒没轮到运行的次数
    pub loop_unscheduled: u64,
}

/// 键鼠事件的作用目标打包进一个原子量：输入任务每个事件读一次，会话循环在切屏/切档时更新。
fn pack_input_target(monitor_index: i32, profile: VideoProfile) -> u64 {
    (u64::from(monitor_index as u32) << 32)
        | (u64::from(profile.width().unwrap_or(0)) << 16)
        | u64::from(profile.height)
}

fn unpack_input_target(v: u64) -> InputTarget {
    InputTarget {
        monitor_index: (v >> 32) as u32 as i32,
        video_width: (v >> 16) as u16,
        video_height: v as u16,
    }
}

/// 不管输入任务怎么结束（流断开、会话退出时被中止），都保证把按着的键抬起来。
struct ReleaseOnDrop(Box<dyn InputInjector>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release_all();
    }
}

/// 仅有实际输入才刷新空闲超时。
struct InputActivity {
    start: Instant,
    last_ms: AtomicU64,
}

impl InputActivity {
    fn mark(&self) {
        self.last_ms.store(self.start.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn idle(&self) -> Duration {
        self.start.elapsed().saturating_sub(Duration::from_millis(self.last_ms.load(Ordering::Relaxed)))
    }
}

async fn run_input_task(
    conn: quinn::Connection,
    injector: Box<dyn InputInjector>,
    target: Arc<AtomicU64>,
    count: Arc<AtomicU64>,
    activity: Arc<InputActivity>,
    log_path: Option<std::path::PathBuf>,
) {
    use std::io::Write;

    let mut injector = ReleaseOnDrop(injector);
    let mut log = log_path.and_then(|p| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .map_err(|err| diag::warn!("host: cannot open input log {}: {err}", p.display()))
            .ok()
    });
    let log_start = Instant::now();
    let mut moves_since_log = 0u32;
    while let Ok(mut rx) = conn.accept_uni().await {
        let mut tag = [0u8; 1];
        if rx.read_exact(&mut tag).await.is_err() || tag[0] != STREAM_TAG_INPUT {
            continue;
        }
        let mut buf = [0u8; INPUT_EVENT_LEN];
        while rx.read_exact(&mut buf).await.is_ok() {
            let event = InputEvent::decode(&buf);
            if let Some(file) = log.as_mut() {
                match &event {
                    Ok(InputEvent::MouseMove { .. } | InputEvent::MouseMoveRel { .. }) => moves_since_log += 1,
                    // 即使显式打开了输入调试日志，也不记录文字（包括密码和候选词）。
                    Ok(InputEvent::Text(_)) => {}
                    decoded => {
                        let _ = writeln!(
                            file,
                            "{:>9.3}s  (+{moves_since_log} moves)  {decoded:?}",
                            log_start.elapsed().as_secs_f64()
                        );
                        moves_since_log = 0;
                    }
                }
            }
            match event {
                Ok(InputEvent::ReleaseAll) => injector.0.release_all(),
                Ok(ev) => {
                    activity.mark();
                    injector.0.inject(ev, unpack_input_target(target.load(Ordering::Relaxed)));
                }
                Err(err) => {
                    diag::warn!("host: input stream error, closing stream: {err:#}");
                    break;
                }
            }
            count.fetch_add(1, Ordering::Relaxed);
        }
        injector.0.release_all();
    }
}

/// 管线槽位：采集编码管线及其事件接收端。
///
/// 拆除顺序很重要：先丢弃接收端，让采集线程阻塞中的发送立刻失败返回；
/// 再把管线本身（`set_state(Null)` + 线程 join，可能耗时数百毫秒）放到阻塞线程池里析构，
/// 不占用 tokio 工作线程，也不会和采集线程互相等待。
struct PipelineSlot {
    pipeline: Option<Box<dyn VideoPipeline>>,
    events: Option<mpsc::Receiver<PipelineEvent>>,
    teardowns: Vec<JoinHandle<()>>,
}

impl PipelineSlot {
    fn new() -> Self {
        Self {
            pipeline: None,
            events: None,
            teardowns: Vec::new(),
        }
    }

    fn is_running(&self) -> bool {
        self.pipeline.is_some()
    }

    fn install(&mut self, pipeline: Box<dyn VideoPipeline>, events: mpsc::Receiver<PipelineEvent>) {
        self.stop();
        self.pipeline = Some(pipeline);
        self.events = Some(events);
    }

    fn stop(&mut self) {
        self.events = None;
        if let Some(p) = self.pipeline.take() {
            self.teardowns.push(tokio::task::spawn_blocking(move || drop(p)));
        }
    }

    /// 等待之前的管线全部析构完成（新建管线前调用，避免新旧管线同时占用采集/编码资源）。
    async fn wait_teardowns(&mut self) {
        for h in self.teardowns.drain(..) {
            let _ = h.await;
        }
    }
}

/// 同一个声音包重复发时隔多久。
fn audio_copy_gap(mode: LatencyMode) -> Duration {
    if mode == LatencyMode::Smooth { AUDIO_COPY_GAP_SMOOTH } else { AUDIO_COPY_GAP }
}

/// 正在采集的系统声音。停掉它要等声卡驱动，会话结束或中途取消时放到阻塞线程上做，不占着 tokio 工作线程。
#[derive(Default)]
struct AudioCapture(Option<Box<dyn Send>>);

impl Drop for AudioCapture {
    fn drop(&mut self) {
        if let Some(capture) = self.0.take()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn_blocking(move || drop(capture));
        }
    }
}

/// 校验控制端请求的显示器序号：不存在时回退到系统主屏（-1）。
fn resolve_monitor(factory: &dyn VideoPipelineFactory, requested: i32) -> i32 {
    if requested < 0 {
        return -1;
    }
    let monitors = factory.enumerate_monitors();
    if monitors.iter().any(|m| m.index as i32 == requested) {
        requested
    } else {
        diag::warn!("host: monitor index {requested} not found (count={}), using primary", monitors.len());
        -1
    }
}

/// 控制端连上后打开的控制流，和它发的第一条消息（应当是 `Hello`）。
pub struct OpenedControl {
    pub tx: quinn::SendStream,
    pub rx: quinn::RecvStream,
    pub hello: ControlMessage,
}

impl OpenedControl {
    /// 控制端是不是只来做网络测试（见 `stream_proto::probe`）。
    pub fn is_probe(&self) -> bool {
        matches!(&self.hello, ControlMessage::Hello { role, .. } if role == stream_proto::probe::PROBE_ROLE)
    }
}

/// 等控制端打开控制流并读出第一条消息。
pub async fn accept_control(conn: &quinn::Connection) -> Result<OpenedControl> {
    let (tx, rx, hello) = tokio::time::timeout(Duration::from_secs(10), async {
        let (tx, mut rx) = conn.accept_bi().await.context("等待控制端打开控制流失败")?;
        let hello = read_control(&mut rx).await?;
        match &hello {
            ControlMessage::Hello { protocol_version: PROTOCOL_VERSION, .. } => Ok((tx, rx, hello)),
            ControlMessage::Hello { protocol_version, .. } => anyhow::bail!("协议版本不匹配: {protocol_version}"),
            _ => anyhow::bail!("首条消息不是 Hello"),
        }
    }).await.context("等待控制端握手超时")??;
    Ok(OpenedControl { tx, rx, hello })
}

pub async fn run_host_session(
    conn: quinn::Connection,
    factory: Arc<dyn VideoPipelineFactory>,
    config: HostSessionConfig,
) -> Result<HostSessionSummary> {
    let opened = accept_control(&conn).await?;
    if opened.is_probe() {
        stream_proto::probe::serve(conn, opened.tx, opened.rx).await?;
        return Ok(HostSessionSummary::default());
    }
    run_host_session_with(conn, opened, factory, config).await
}

/// 同 [`run_host_session`]，控制流和 `Hello` 已经由调用方读出来了。
pub async fn run_host_session_with(
    conn: quinn::Connection,
    opened: OpenedControl,
    factory: Arc<dyn VideoPipelineFactory>,
    config: HostSessionConfig,
) -> Result<HostSessionSummary> {
    let OpenedControl { tx: mut ctrl_tx, rx: mut ctrl_rx, hello } = opened;
    // 版本在 accept_control 里核对过了
    let ControlMessage::Hello { capabilities: client_caps, .. } = hello else {
        anyhow::bail!("首条消息不是 Hello: {hello:?}");
    };

    let injector = factory.create_input_injector();
    let clipboard_session = if config.allow_clipboard && config.source == CaptureSource::Desktop {
        factory.create_clipboard_session()
    } else {
        None
    };
    let host_caps = Capabilities {
        codecs: factory.supported_codecs(),
        max_height: 2160,
        max_fps: 144,
        rate_control: true,
        encoders: factory.encoders(),
        latency_modes: true,
        unicode_input: injector.as_ref().is_some_and(|i| i.supports_unicode_input()),
        relative_mouse: injector.as_ref().is_some_and(|i| i.supports_relative_mouse()),
        cursor_position: config.source == CaptureSource::Desktop && factory.supports_cursor_position(),
        clipboard: clipboard_session.is_some(),
        platform: std::env::consts::OS.into(),
        controller_only: false,
        whole_frame_fec: false,
    };
    // 控制端选的编码器；None 是自动选
    let mut active_encoder: Option<String> = None;
    // 控制端选的延迟模式
    let mut latency_mode = LatencyMode::LowLatency;
    // 只用双方都支持的编码；控制端要了别的就退回 H.264（所有设备必选）
    let usable_codecs: Vec<Codec> =
        host_caps.codecs.iter().copied().filter(|c| client_caps.codecs.contains(c)).collect();
    let fix_codec = move |mut profile: VideoProfile| {
        if !usable_codecs.contains(&profile.codec) {
            diag::warn!("host: {} not supported by both sides, using H.264", profile.codec);
            profile.codec = Codec::H264;
        }
        profile
    };

    let mut active_profile = fix_codec(config.default_profile);
    let mut active_monitor = resolve_monitor(factory.as_ref(), config.default_monitor);
    write_control(
        &mut ctrl_tx,
        &ControlMessage::HostState {
            monitors: factory.enumerate_monitors(),
            active_monitor,
            active_profile,
            capabilities: host_caps.clone(),
        },
    )
    .await?;

    // 控制流读取放到独立任务中，避免 select! 取消 read_exact 造成状态破坏。
    // 心跳到达时刻也在这里记录：会话循环被阻塞时不会把排队中的心跳误判为超时。
    let hb_base = Instant::now();
    let last_hb_ms = Arc::new(AtomicU64::new(0));
    let (ctrl_in_tx, mut ctrl_in_rx) = mpsc::channel::<ControlMessage>(64);
    let reader_hb = last_hb_ms.clone();
    let reader_conn = conn.clone();
    let ctrl_reader = AbortOnDropHandle::new(tokio::spawn(async move {
        loop {
            let Ok(msg) = read_control(&mut ctrl_rx).await else {
                // FIN/reset is terminal, even when the peer's endpoint is still alive.
                // Closing also wakes a writer blocked on stream flow control.
                reader_conn.close(0u32.into(), b"control closed");
                break;
            };
            if matches!(msg, ControlMessage::Heartbeat { .. } | ControlMessage::StartStream { .. }) {
                reader_hb.store(hb_base.elapsed().as_millis() as u64, Ordering::Relaxed);
            }
            if ctrl_in_tx.send(msg).await.is_err() {
                break;
            }
        }
    }));
    let heartbeat_age =
        || hb_base.elapsed().saturating_sub(Duration::from_millis(last_hb_ms.load(Ordering::Relaxed)));
    // Independent of the media loop: it can be waiting for a control write.
    // Re-read the last arrival at the deadline so a resumed stream stays alive.
    let timeout = config.controller_timeout.max(config.heartbeat_timeout);
    let watchdog_conn = conn.clone();
    let watchdog_hb = last_hb_ms.clone();
    let watchdog = AbortOnDropHandle::new(tokio::spawn(async move {
        loop {
            let last = Duration::from_millis(watchdog_hb.load(Ordering::Relaxed));
            let age = hb_base.elapsed().saturating_sub(last);
            if age >= timeout {
                diag::warn!("host: no controller heartbeat for {age:?}, releasing session");
                // Not a deliberate host disconnect. A paired client may reconnect.
                watchdog_conn.close(0u32.into(), b"heartbeat timeout");
                return;
            }
            tokio::time::sleep(timeout - age).await;
        }
    }));

    // 数据报接收任务：立即处理 ClockPing（零排队）与 VideoNack（微秒级重传）
    let clock = MonotonicClock::new();
    let send_cache = Arc::new(Mutex::new(FrameSendCache::default()));
    let rtx_count = Arc::new(AtomicU64::new(0));
    let dgram_conn = conn.clone();
    let dgram_cache = send_cache.clone();
    let dgram_clock = clock.clone();
    let dgram_rtx = rtx_count.clone();
    // 只有控制端报告重丢包且线路满载时才暂停重传。
    let heavy_loss = Arc::new(AtomicBool::new(false));
    let dgram_heavy = heavy_loss.clone();
    let pace_rate = Arc::new(AtomicU64::new(pace_rate_for(
        active_profile.target_bitrate_kbps(config.bitrate_override_kbps),
    )));
    // 交给限速器的字节数和它已经发出去的字节数，差值就是正在排队的量
    let pace_queued = Arc::new(AtomicU64::new(0));
    // 只算新的画面（视频包和冗余包，不含重传）：发送节奏的下限按它定
    let video_queued = Arc::new(AtomicU64::new(0));
    let pacer_counters = PacerCounters::default();
    let pace_wait = pacer_counters.max_wait_us.clone();
    let pace_sent = pacer_counters.sent_bytes.clone();
    let pace_stale = pacer_counters.stale_dropped.clone();
    // 其中首发包的个数：接收报告里的丢包要扣掉这部分（主机自己丢的，不是线路丢的）
    let pace_stale_primary = pacer_counters.stale_primary.clone();
    let pace_too_large = pacer_counters.too_large.clone();
    let pace_keyframe_needed = pacer_counters.keyframe_needed.clone();
    let pace_gated = pacer_counters.gated.clone();
    let local = is_local_ip(conn.remote_address().ip());
    let wan_start = if local { None } else { factory.wan_startup_kbps() };
    let smooth_bursts = wan_start.is_some();
    let (pacer, dgram_pacer, pacer_task) = spawn_pacer(conn.clone(), pace_rate.clone(), pacer_counters, smooth_bursts);
    let backlog_bytes = || pace_queued.load(Ordering::Relaxed).saturating_sub(pace_sent.load(Ordering::Relaxed));
    // 接收报告、定时采样、切档也走同一个入口，避免大帧尚未发完就恢复到档位峰值。
    let update_pace = |kbps, rate: &RateController, input, mode, incoming: u64| {
        let pending = backlog_bytes().saturating_add(incoming);
        let base = pace_rate_limited(kbps, rate, input, mode);
        let speed = if incoming > 0 && pending * 1000 > base * 16 && may_drain(local, rate, mode) {
            let path = conn.stats().path;
            let queued = quic_queued(&conn);
            drain_rate(base, pending, path.rtt, path.cwnd, queued)
        } else if smooth_bursts {
            wan_pace(base, pending, input)
        } else {
            base
        };
        pace_rate.store(speed, Ordering::Relaxed);
        speed
    };
    let mut pacer_task = AbortOnDropHandle::new(pacer_task);
    let gate = Arc::new(GateControl::new(active_profile.target_bitrate_kbps(config.bitrate_override_kbps)));
    let _gate_task = AbortOnDropHandle::new(tokio::spawn(run_gate(conn.clone(), gate.clone(), pace_queued.clone(), pace_sent.clone())));
    // 上一次接收报告时交给发送队列的字节数，算这段时间发了多少
    let mut offered_mark = (Instant::now(), 0u64);
    // 节拍器任务已经结束（发送失败）：不能再 await 它的句柄
    let mut pacer_done = false;
    let mut stale_primary_at_report = 0u64;
    let repair_backlog = if smooth_bursts { WAN_RTX_MAX_BACKLOG } else { RTX_MAX_BACKLOG };
    let dgram_queued = pace_queued.clone();
    let dgram_sent = pace_sent.clone();
    let dgram_pace_rate = pace_rate.clone();
    let dgram_task = tokio::spawn(async move {
        while let Ok(bytes) = dgram_conn.read_datagram().await {
            let Ok(msg) = Datagram::decode_bytes(bytes) else {
                continue;
            };
            match msg {
                Datagram::ClockPing(ping) => {
                    let host_rx_us = dgram_clock.now_us();
                    let pong = ClockPong {
                        seq: ping.seq,
                        client_tx_us: ping.client_tx_us,
                        host_rx_us,
                        host_tx_us: dgram_clock.now_us(),
                    };
                    let _ = dgram_conn.send_datagram(pong.encode());
                }
                Datagram::VideoNack(nack) => {
                    // 丢包很重，或发送队列已经排了不少：补发只会更堵（每个补发的包又可能被丢、再被要一次）
                    if dgram_heavy.load(Ordering::Relaxed) { continue; }
                    let mut cache = dgram_cache.lock().unwrap_or_else(|e| e.into_inner());
                    cache.retransmit(&nack, |shard| {
                        let backlog = dgram_queued.load(Ordering::Relaxed)
                            .saturating_sub(dgram_sent.load(Ordering::Relaxed));
                        let max = dgram_pace_rate.load(Ordering::Relaxed) * repair_backlog.as_millis() as u64 / 1000;
                        let size = (VIDEO_HEADER_LEN + shard.payload.len()) as u64;
                        if backlog.saturating_add(size) > max { return false; }
                        let Ok(permit) = dgram_pacer.try_reserve() else { return false };
                        let Ok(packet) = shard.encode() else { return false };
                        dgram_queued.fetch_add(packet.len() as u64, Ordering::Relaxed);
                        permit.send((Instant::now(), packet, false));
                        dgram_rtx.fetch_add(1, Ordering::Relaxed);
                        true
                    });
                }
                _ => {}
            }
        }
    });

    let dgram_task = AbortOnDropHandle::new(dgram_task);

    // 键鼠输入任务：独立于会话循环，采集管线重建期间也不耽误输入
    let input_target = Arc::new(AtomicU64::new(pack_input_target(active_monitor, active_profile)));
    let input_count = Arc::new(AtomicU64::new(0));
    let activity = Arc::new(InputActivity { start: Instant::now(), last_ms: AtomicU64::new(0) });
    let input_task = injector.map(|injector| {
        AbortOnDropHandle::new(tokio::spawn(run_input_task(
            conn.clone(),
            injector,
            input_target.clone(),
            input_count.clone(),
            activity.clone(),
            config.input_log.clone(),
        )))
    });
    let control_active = Arc::new(AtomicBool::new(false));
    let _clipboard_task = if host_caps.clipboard && client_caps.clipboard {
        clipboard_session.map(|sess| {
            crate::clipboard::spawn_host_clipboard(
                conn.clone(),
                sess,
                control_active.clone(),
                config.clipboard_allowed_check.clone(),
            )
        })
    } else {
        drop(clipboard_session);
        None
    };

    // 双方都支持位置同步时，开流前就禁用采集器的光标合成，切换控制也不再碰 DXGI。
    let cursor_position = client_caps.cursor_position && host_caps.cursor_position;
    let mut positions = crate::cursor::CursorPositions::default();
    let mut cursor_requested = cursor_position;
    let mut cursor_embedded = true;
    let mut cursor_watch = None;
    let mut cursor_rx = mpsc::channel::<CursorUpdate>(1).1;
    let mut audio_requested = false;
    // 控制端是控制链的终点，本机正在播放的远程声音传给它不会绕回来
    let relay_playback = client_caps.controller_only;
    let mut audio_generation = None;
    let mut audio_capture = AudioCapture::default();
    let mut audio_rx = mpsc::channel::<bytes::Bytes>(1).1;
    let mut audio_seq = 0u32;
    // 丢包时要重复发的声音包：(什么时候发, 内容, 还要发几份)
    let mut audio_copies = std::collections::VecDeque::<(Instant, bytes::Bytes, u32)>::new();

    let mut summary = HostSessionSummary::default();
    // 自动调码率：上限是档位码率，按控制端的接收报告往下调
    let mut rate = RateController::new(active_profile.target_bitrate_kbps(config.bitrate_override_kbps), Instant::now());
    // 每帧带多少冗余包：按丢包率和线路容量定
    let mut redundancy = Redundancy::default();
    // 交给发送队列的平均速率（字节每秒，平滑过），发送节奏不能低于它
    let mut peak_pace = 0u64;
    let mut report_peak = 0u64;
    let mut input_rate = 0.0f64;
    let mut input_mark = (Instant::now(), 0u64);
    let mut streaming = false;
    // 因心跳超时暂停（而不是控制端主动 StopStream）：心跳恢复后自动重新开流
    let mut paused_by_timeout = false;
    let mut active_api = match config.capture_api {
        CaptureApi::Auto => factory.automatic_capture_api(config.source, config.capture_mode),
        other => other,
    };
    // 换显示器时回到最初的采集方式重新判断（那块屏可能 WGC 也能采，DXGI 全屏场景要慢约 20 ms）
    let initial_api = active_api;
    let mut capture_confirmed = false;
    // 当前编码器连续几次启动后一帧都没出（比如笔记本上 NVENC 管线一起来就结束）；到 DEAD_START_LIMIT 次就换下一个编码器
    let mut dead_starts: u32 = 0;
    let mut running_encoder: Option<String> = None;
    let mut given_up_encoders: GivenUp = GIVEN_UP_ENCODERS.lock().map(|g| g.clone()).unwrap_or_default();
    // 当前这条管线启动后出过帧没有
    let mut frame_since_start = false;
    let mut video = VideoRecovery::default();
    let restart_at = config.video_restart_at.filter(|_| config.source == CaptureSource::Desktop);
    let mut video_failed = false;

    let mut slot = PipelineSlot::new();
    let mut rebuild_at: Option<Instant> = None;
    let mut failures: u32 = 0;
    let mut last_frame_at = Instant::now();
    let mut started_at = Instant::now();
    let mut last_keyframe_at = Instant::now().checked_sub(KEYFRAME_COOLDOWN).unwrap_or_else(Instant::now);
    // 只统计会话主动请求的关键帧，管线启动、切档位自带的关键帧不算。
    let mut keyframe_streak = 0u32;
    let mut last_forced_at: Option<Instant> = None;
    let mut keyframe_pending = false;
    let mut frames_since_key = 0u32;
    let mut last_layout = if config.source == CaptureSource::Desktop {
        Some(factory.display_layout_fingerprint())
    } else {
        None
    };

    let mut oversized_idrs = 0;
    let mut frame_id: u32 = 0;
    let mut seq: u32 = 1;
    let mut timing_samples: Vec<(u32, u32)> = Vec::new();

    let mut last_repair_count = 0;
    let mut tick_100ms = tokio::time::interval(CHECK_INTERVAL);
    let mut loop_watch = LoopWatch::new("host", CHECK_INTERVAL);
    let mut interruptions = InterruptionWatch::default();
    let mut tick_layout = tokio::time::interval(LAYOUT_CHECK_INTERVAL);
    let mut tick_stats = tokio::time::interval(STATS_INTERVAL);
    // 每秒写一行日志用的计数
    let (mut stat_frames, mut stat_bytes, mut stat_keyframes, mut stat_kf_requests) = (0u64, 0u64, 0u64, 0u64);
    let (mut min_cwnd, mut peak_quic_queue) = (u64::MAX, 0usize);
    let mut nal_stats = crate::NalStats::default();
    let mut stat_at = Instant::now();
    diag::log!("host: session start peer={} host_encode={:?} client_decode={:?}", conn.remote_address(), host_caps.codecs, client_caps.codecs);

    loop {
        loop_watch.idle();
        if conn.close_reason().is_some() { break; }
        input_target.store(pack_input_target(active_monitor, active_profile), Ordering::Relaxed);
        gate.kbps.store(rate.current_kbps(), Ordering::Relaxed);

        // A fresh channel per capture prevents stale producer callbacks leaking across restarts.
        let desired_audio = (streaming && audio_requested).then(|| {
            // 转发时不排除任何进程，播放进程变了也不用重启采集
            if relay_playback { 0 } else { factory.audio_generation() }
        });
        if desired_audio != audio_generation {
            loop_watch.enter("audio start");
            audio_generation = desired_audio;
            let old = audio_capture.0.take();
            audio_rx.close();
            let (tx, rx) = mpsc::channel(32);
            audio_rx = rx;
            let f = factory.clone();
            audio_capture.0 = tokio::task::spawn_blocking(move || {
                drop(old);
                desired_audio.and_then(|_| f.start_audio_capture(tx, relay_playback))
            }).await.ok().flatten();
            if desired_audio.is_some() && audio_capture.0.is_none() {
                diag::warn!("host: cannot capture system audio, session has no sound");
            }
            loop_watch.idle();
        }
        loop_watch.enter("cursor watcher");
        if streaming && cursor_requested && cursor_watch.is_none() {
            let (tx, rx) = mpsc::channel(8);
            cursor_rx = rx;
            let position = cursor_position.then(|| positions.start());
            cursor_watch = factory.watch_cursor(tx, position);
            if cursor_watch.is_none() {
                cursor_requested = false;
                diag::warn!("host: cursor watcher unavailable, using embedded cursor");
            }
        } else if !streaming || !cursor_requested {
            cursor_rx.close();
            cursor_watch = None;
        }
        if cursor_embedded != cursor_watch.is_none() {
            cursor_embedded = cursor_watch.is_none();
            if let Some(p) = slot.pipeline.as_ref()
                && let Err(err) = p.set_cursor_embedded(cursor_embedded)
            {
                diag::warn!("host: switching embedded cursor failed: {err:#}");
            }
        }
        loop_watch.idle();

        // 显卡驱动重载后，旧插件仍绑定失效的 LUID。同一进程里重建管线无法修复。
        // 只在真实故障后枚举，正常推流、切屏、心跳暂停均不触发。
        if streaming && video.recovering && config.source == CaptureSource::Desktop {
            let changed = if video.take_check() {
                loop_watch.enter("adapter check");
                let f = factory.clone();
                let check = tokio::task::spawn_blocking(move || f.adapters_changed());
                // 枚举超时也只能当作未知，不能据此认定显卡已经更换。
                let changed = matches!(tokio::time::timeout(Duration::from_secs(2), check).await, Ok(Ok(true)));
                loop_watch.idle();
                changed
            } else {
                false
            };
            if (changed || video.exhausted()) && heartbeat_age() < config.heartbeat_timeout {
                video_failed = conn.close_reason().is_none();
                diag::warn!("host: video recovery exhausted or GPU changed (adapters_changed={changed})");
                break;
            }
        }

        // 如需创建/重建采集编码管线（在阻塞线程池里创建，不占用 tokio 工作线程）
        if streaming && !slot.is_running() && rebuild_at.is_none_or(|t| Instant::now() >= t) {
            if active_encoder.is_none()
                && let Some(default) = host_caps.encoders.iter().find(|e| e.codecs.contains(&active_profile.codec))
                && gave_up(&given_up_encoders, &default.id, active_profile.codec)
            {
                active_encoder = next_encoder(&given_up_encoders, &host_caps.encoders, active_profile.codec);
            }
            if let Some(initial) = wan_start {
                // 切屏、切分辨率和重连都会重建编码器，首帧与第一次开流一样会突发。
                rate.start_ramp(initial, Instant::now());
                report_peak = 0;
            }
            let cap_cfg = CaptureConfig {
                source: config.source,
                capture_api: active_api,
                capture_mode: config.capture_mode,
                monitor_index: active_monitor,
                profile: active_profile,
                bitrate_override_kbps: config.bitrate_override_kbps,
                wan_initial_kbps: wan_start.map(|_| rate.current_kbps()),
                max_qp_override: config.max_qp_override,
                keyframe_interval_secs: config.keyframe_interval_secs,
                cursor_embedded,
                encoder_id: active_encoder.clone(),
                latency_mode,
                relay_playback,
            };
            let (ev_tx, ev_rx) = mpsc::channel(16);
            loop_watch.enter("pipeline creation");
            let f = factory.clone();
            let create = async {
                slot.wait_teardowns().await;
                tokio::task::spawn_blocking(move || f.create(&cap_cfg, ev_tx))
                    .await
                    .map_err(|e| anyhow::anyhow!("创建管线的线程异常退出: {e}"))
                    .and_then(|r| r)
            };
            let Some(created) = wait_for_driver(restart_at, create).await else {
                diag::warn!("host: video pipeline creation or teardown timed out, requesting a fresh agent");
                video_failed = true;
                break;
            };
            match created {
                Ok(p) => {
                    if let Some(fps) = p.effective_fps()
                        && fps < active_profile.fps && stream_proto::profile::SUPPORTED_FPS.contains(&fps)
                    {
                        diag::warn!("host: encoder level limits {}p{} to {fps} fps", active_profile.height, active_profile.fps);
                        active_profile.fps = fps;
                        rate.set_ceiling(active_profile.target_bitrate_kbps(config.bitrate_override_kbps), Instant::now());
                        heavy_loss.store(false, Ordering::Relaxed);
                    }
                    if rate.current_kbps() < p.current_bitrate_kbps() {
                        let _ = p.set_bitrate_kbps(rate.current_kbps());
                    }
                    running_encoder = p.encoder_id();
                    frame_since_start = false;
                    let frame_gate = p.frame_gate();
                    pace_gated.store(frame_gate.is_some(), Ordering::Relaxed);
                    gate.install(frame_gate);
                    slot.install(p, ev_rx);
                    rebuild_at = None;
                    started_at = Instant::now();
                    input_rate = 0.0;
                    input_mark = (started_at, video_queued.load(Ordering::Relaxed));
                    update_pace(rate.current_kbps(), &rate, input_rate, latency_mode, 0);
                    last_frame_at = Instant::now();
                    // 新管线第一帧就是 IDR
                    last_keyframe_at = Instant::now();
                    keyframe_pending = false;
                    timing_samples.clear();
                    // 自动选到的是这个进程里已经放弃过的编码器：直接换，不再黑屏试三次
                    if active_encoder.is_none()
                        && let Some(current) = running_encoder.as_ref()
                        && gave_up(&given_up_encoders, current, active_profile.codec)
                        && let Some(next) = next_encoder(&given_up_encoders, &host_caps.encoders, active_profile.codec)
                    {
                        diag::warn!("host: encoder {current} failed earlier in this run, using {next}");
                        active_encoder = Some(next);
                        slot.stop();
                        rebuild_at = Some(Instant::now());
                    }
                }
                Err(err) if !factory.retry_capture_errors() => {
                    diag::warn!("host: capture unavailable, ending session: {err:#}");
                    conn.close(0u32.into(), &stream_proto::host_ended_reason("capture-unavailable"));
                    break;
                }
                Err(err) => {
                    video.failed();
                    let wgc_fallback_possible = config.capture_api == CaptureApi::Auto
                        && config.source == CaptureSource::Desktop
                        && active_api == CaptureApi::Wgc
                        && !capture_confirmed;
                    // 采集元素自己起不来（不是编码器不支持之类）。双显卡笔记本上以系统服务身份运行时，
                    // 用核显的设备做 WGC 采集会失败（2026-12-11 GUOSHUCHENG），这时先换 DXGI，编码器不变
                    let text = format!("{err:#}");
                    let capture_failed = text.contains("(capture:");
                    // 要采的那块屏刚拔掉，布局检查还没轮到：换采集方式、换编码器都没用，等它把屏换掉
                    let monitor_gone = config.source == CaptureSource::Desktop
                        && resolve_monitor(factory.as_ref(), active_monitor) != active_monitor;
                    if !monitor_gone && wgc_fallback_possible && (capture_failed || active_encoder.is_none()) {
                        diag::warn!(
                            "host: WGC start failed{}, falling back to DXGI: {err:#}",
                            active_encoder.as_deref().map(|e| format!(" with encoder {e}")).unwrap_or_default()
                        );
                        active_api = CaptureApi::Dxgi;
                        summary.fell_back_to_dxgi = true;
                        rebuild_at = Some(Instant::now());
                    } else if let Some(id) = (!monitor_gone && !capture_start_fault(&text)).then(|| active_encoder.take().or_else(|| {
                        // 自动编码器在 create 里就失败时没有 running_encoder，也要尝试其他显卡。
                        host_caps.encoders.iter()
                            .find(|e| e.codecs.contains(&active_profile.codec))
                            .filter(|e| !gave_up(&given_up_encoders, &e.id, active_profile.codec))
                            .map(|e| e.id.clone())
                    })).flatten() {
                        // 这个编码器在本次会话里起不来（比如它不支持当前格式、采集换了 DXGI 也不行）：
                        // 记下来换下一个，没有了才退回自动选。只记在本次会话里，不进进程级名单。
                        // 以前直接退回自动，自动又选到放弃过的编码器、再换回这个，两个之间每秒来回几次停不下来
                        if !gave_up(&given_up_encoders, &id, active_profile.codec) {
                            given_up_encoders.push((id.clone(), active_profile.codec));
                        }
                        let next = next_encoder(&given_up_encoders, &host_caps.encoders, active_profile.codec);
                        diag::warn!(
                            "host: encoder {id} failed to start, {}: {err:#}",
                            next.as_deref().map(|n| format!("trying {n}")).unwrap_or_else(|| "falling back to automatic".into())
                        );
                        active_encoder = next;
                        rebuild_at = Some(Instant::now());
                    } else {
                        failures += 1;
                        let delay_ms = (500u64 << (failures - 1).min(4)).min(5000);
                        diag::warn!("host: capture pipeline start failed, retrying in {delay_ms} ms: {err:#}");
                        rebuild_at = Some(Instant::now() + Duration::from_millis(delay_ms));
                    }
                }
            }
        }

        loop_watch.idle();

        // 同一冷却窗口里的请求只生成一张恢复帧，也只调整一次码率。
        // 直接在下一轮处理，避免等到 100 ms 的心跳检查才响应。
        if streaming && keyframe_pending && last_keyframe_at.elapsed() >= keyframe_cooldown(keyframe_streak)
            && let Some(p) = slot.pipeline.as_ref()
        {
            loop_watch.enter("keyframe request");
            if let Some(initial) = wan_start {
                let backlogged = backlog_bytes() * 1000 > pace_rate.load(Ordering::Relaxed) * 30;
                if let Some(kbps) = rate.prepare_refresh(initial, backlogged, Instant::now()) {
                    diag::log!("host: recovery bitrate {kbps} kbps, backlogged={backlogged}");
                    if let Err(err) = p.set_bitrate_kbps(kbps) {
                        diag::warn!("host: changing recovery bitrate failed: {err:#}");
                    }
                    input_mark = (Instant::now(), video_queued.load(Ordering::Relaxed));
                    input_rate = input_rate.min(f64::from(kbps) * 125.);
                }
            }
            if let Err(err) = p.force_keyframe() {
                diag::warn!("host: requesting a keyframe failed: {err:#}");
            }
            keyframe_streak = next_keyframe_streak(keyframe_streak, last_forced_at);
            last_keyframe_at = Instant::now();
            last_forced_at = Some(last_keyframe_at);
            keyframe_pending = false;
            summary.keyframes_forced += 1;
        }

        loop_watch.idle();
        tokio::select! {
            _ = conn.closed() => break,
            ctrl_msg = ctrl_in_rx.recv() => {
                loop_watch.enter("control message");
                match ctrl_msg {
                    Some(ControlMessage::StartStream { profile, monitor_index }) => {
                        diag::log!("host: client requested stream start profile=\"{}\" monitor={monitor_index}", profile.log_label());
                        if profile.is_valid() {
                            active_profile = fix_codec(profile);
                        }
                        rate.set_ceiling(active_profile.target_bitrate_kbps(config.bitrate_override_kbps), Instant::now());
                        report_peak = 0;
                        heavy_loss.store(false, Ordering::Relaxed);
                        update_pace(rate.current_kbps(), &rate, 0.0, latency_mode, 0);
                        active_monitor = resolve_monitor(factory.as_ref(), monitor_index);
                        positions.refresh();
                        streaming = true;
                        paused_by_timeout = false;
                        slot.stop();
                        rebuild_at = Some(Instant::now());
                        send_cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
                    }
                    Some(ControlMessage::StopStream) => {
                        video = Default::default();
                        streaming = false;
                        paused_by_timeout = false;
                        slot.stop();
                        rebuild_at = None;
                        (dead_starts, failures) = (0, 0);
                        send_cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
                    }
                    Some(ControlMessage::SetProfile { profile }) => {
                        let profile = fix_codec(profile);
                        if profile.is_valid() && profile != active_profile {
                            // 帧率变化需要采集端重新协商，在线改 caps 容易触发 not-negotiated，直接重建
                            let needs_rebuild = profile.codec != active_profile.codec
                                || profile.fps != active_profile.fps;
                            let quality_only = !needs_rebuild && profile.height == active_profile.height;
                            if profile.codec != active_profile.codec {
                                // 失败次数是上一种格式的
                                (dead_starts, failures) = (0, 0);
                            }
                            active_profile = profile;
                            rate.set_ceiling(profile.target_bitrate_kbps(config.bitrate_override_kbps), Instant::now());
                            if let Some(initial) = wan_start {
                                rate.start_ramp(initial, Instant::now());
                            }
                            heavy_loss.store(false, Ordering::Relaxed);
                            report_peak = 0;
                            input_rate = 0.0;
                            input_mark = (Instant::now(), video_queued.load(Ordering::Relaxed));
                            update_pace(rate.current_kbps(), &rate, input_rate, latency_mode, 0);
                            if streaming {
                                let mut rebuild = needs_rebuild || !slot.is_running();
                                if !rebuild && let Some(p) = slot.pipeline.as_ref() {
                                    // Mac 切换画质只改码率，原有参考帧和解码参数仍然有效。
                                    if smooth_bursts && quality_only && p.set_bitrate_kbps(rate.current_kbps()).is_ok() {
                                        continue;
                                    }
                                    match p.update_profile(
                                        profile,
                                        config.bitrate_override_kbps,
                                        config.max_qp_override,
                                        config.keyframe_interval_secs,
                                    ) {
                                        // update_profile 内部已强制关键帧
                                        Ok(()) => {
                                            if rate.current_kbps() < p.current_bitrate_kbps() {
                                                let _ = p.set_bitrate_kbps(rate.current_kbps());
                                            }
                                            last_keyframe_at = Instant::now();
                                            keyframe_pending = false;
                                            summary.keyframes_forced += 1;
                                        }
                                        Err(err) => {
                                            diag::warn!("host: live profile switch failed, rebuilding pipeline: {err:#}");
                                            rebuild = true;
                                        }
                                    }
                                }
                                if rebuild {
                                    slot.stop();
                                    rebuild_at = Some(Instant::now());
                                    summary.rebuild_count += 1;
                                }
                            }
                        }
                    }
                    Some(ControlMessage::SetEncoder { id }) => {
                        let known = id.as_ref().is_none_or(|id| host_caps.encoders.iter().any(|e| &e.id == id));
                        if !known {
                            diag::warn!("host: client asked for unknown encoder {id:?}, ignoring");
                        } else if id != active_encoder {
                            diag::log!("host: client switched encoder to {}", id.as_deref().unwrap_or("auto"));
                            active_encoder = id;
                            // 失败次数是上一个编码器的
                            (dead_starts, failures) = (0, 0);
                            if streaming {
                                slot.stop();
                                rebuild_at = Some(Instant::now());
                                summary.rebuild_count += 1;
                            }
                        }
                    }
                    Some(ControlMessage::SetLatencyMode { mode }) => {
                        if mode != latency_mode {
                            diag::log!("host: client switched latency mode to {}", mode.key());
                            // 只有流畅模式用不同的编码器预设；在低延迟和均衡之间切换不用重建
                            let preset_changed = (mode == LatencyMode::Smooth) != (latency_mode == LatencyMode::Smooth);
                            latency_mode = mode;
                            if let Some(p) = slot.pipeline.as_ref() {
                                update_pace(p.current_bitrate_kbps(), &rate, input_rate, latency_mode, 0);
                            }
                            if streaming && preset_changed {
                                slot.stop();
                                rebuild_at = Some(Instant::now());
                                summary.rebuild_count += 1;
                            }
                        }
                    }
                    Some(ControlMessage::SetMonitor { monitor_index }) => {
                        let monitor_index = resolve_monitor(factory.as_ref(), monitor_index);
                        if monitor_index != active_monitor {
                            active_monitor = monitor_index;
                            positions.refresh();
                            // 新的屏可能接在另一块显卡上（双显卡笔记本的自带屏常在核显上），上一块屏上 WGC
                            // 能用不代表这块也能：重新允许“WGC 起不来就换 DXGI”。以前出过画面就不再回退，
                            // 系统服务里切到核显那块屏会一直重试、画面停在上一块屏（2026-12-11 GUOSHUCHENG）
                            active_api = initial_api;
                            capture_confirmed = false;
                            (dead_starts, failures) = (0, 0);
                            if streaming {
                                slot.stop();
                                rebuild_at = Some(Instant::now());
                                summary.rebuild_count += 1;
                            }
                        }
                    }
                    Some(ControlMessage::SetAudio { enabled }) => {
                        audio_requested = enabled;
                    }
                    Some(ControlMessage::SetCursorMode { embedded }) if !cursor_position => {
                        cursor_requested = !embedded;
                        control_active.store(!embedded, Ordering::Release);
                    }
                    Some(ControlMessage::SetControl { enabled }) if cursor_position => {
                        control_active.store(enabled, Ordering::Release);
                        if !enabled {
                            positions.refresh();
                        }
                        diag::log!("host: control={enabled} client_cursor=true");
                    }
                    Some(ControlMessage::RequestKeyframe) => {
                        stat_kf_requests += 1;
                        keyframe_pending = true;
                    }
                    Some(ControlMessage::ReceiverReport { received, lost, rx_kbps }) => {
                        stream_proto::courtesy::note_video_loss(received.into(), lost.into());
                        // 新帧/定时采样可能刚刚改变节奏。用这个报告周期实际采用的峰值判断是否由我方限速。
                        let measured = std::mem::take(&mut report_peak);
                        let pace = if !smooth_bursts || measured == 0 { pace_rate.load(Ordering::Relaxed) } else { measured };
                        let pace_kbps = (pace * 8 / 1000) as u32;
                        let stale_primary = pace_stale_primary.load(Ordering::Relaxed);
                        let own_drops = stale_primary.saturating_sub(stale_primary_at_report).min(u64::from(u32::MAX)) as u32;
                        stale_primary_at_report = stale_primary;
                        let before_kbps = rate.current_kbps();
                        note_interruption(&mut interruptions, &conn, &gate);
                        // 刚断过线：丢的是中断期间的包，不能当成带宽不够
                        let interrupted = lost > 0 && interruptions.just_recovered(Instant::now());
                        let mut change = if interrupted {
                            rate.on_interruption(Instant::now())
                        } else {
                            rate.on_report(Instant::now(), received, lost, own_drops, rx_kbps, pace_kbps)
                        };
                        let offered = video_queued.load(Ordering::Relaxed);
                        let offered_kbps = (offered.saturating_sub(offered_mark.1) as f64 * 8.0
                            / 1000.0 / offered_mark.0.elapsed().as_secs_f64().max(0.1)) as u32;
                        offered_mark = (Instant::now(), offered);
                        // 能拦住新画面的管线才按排队降码率：其他后端保持原来的规则
                        if gate.gate().is_some()
                            && let Some(queue) = gate.monitor().on_report(Instant::now(), offered_kbps, rx_kbps)
                            && !matches!(change, Some(RateChange::Decrease | RateChange::BurstDecrease))
                            && let Some(queued) = rate.on_queue(Instant::now(), rx_kbps, queue.offered_kbps, queue.sustained)
                        {
                            diag::log!(
                                "host: link is queueing, frames held {} ms, rtt at least {} ms above normal, offered {} kbps",
                                queue.held.as_millis(), queue.standing.as_millis(), queue.offered_kbps
                            );
                            change = Some(queued);
                        }
                        heavy_loss.store(rate.suspend_rtx(), Ordering::Relaxed);
                        let limited = rate.capacity_kbps().is_some();
                        if interrupted {
                            redundancy.on_interruption(limited);
                        } else {
                            redundancy.on_report(Instant::now(), received, lost.saturating_sub(own_drops), limited);
                        }
                        if let Some(change) = change {
                            let kbps = rate.current_kbps();
                            diag::log!(
                                "host: rate {} to {kbps} kbps (ceiling {} kbps, lost {lost}/{} pkts of which {own_drops} dropped by our own queue, rx {rx_kbps} kbps, pace {pace_kbps} kbps, link estimate {:?} kbps)",
                                change.label(),
                                rate.ceiling_kbps(),
                                received.saturating_add(lost),
                                rate.capacity_kbps(),
                            );
                            if let Some(p) = slot.pipeline.as_ref() {
                                // 码率没变（只放开了节奏）就不碰编码器：有的编码器改属性会出关键帧
                                if kbps != before_kbps
                                    && let Err(err) = p.set_bitrate_kbps(kbps)
                                {
                                    diag::warn!("host: changing encoder bitrate failed: {err:#}");
                                }
                                if kbps < before_kbps {
                                    // 降码率前的旧样本不能把发送速度撑在之前的高位，
                                    // 否则接下来的关键帧还按旧速度往外冲，照样被丢。
                                    input_mark = (Instant::now(), video_queued.load(Ordering::Relaxed));
                                    input_rate = input_rate.min(f64::from(kbps) * 125.);
                                }
                                update_pace(kbps, &rate, input_rate, latency_mode, 0);
                            }
                        }
                    }
                    Some(ControlMessage::Heartbeat { seq: hb_seq }) => {
                        let _ = write_control(&mut ctrl_tx, &ControlMessage::HeartbeatAck {
                            seq: hb_seq,
                            video_recovering: streaming && video.recovering,
                        }).await;
                    }
                    Some(_) => {}
                    None => break,
                }
            }

            ev = async {
                match slot.events.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                loop_watch.enter("pipeline event");
                match ev {
                    Some(PipelineEvent::Frame(mut frame)) => {
                        // 在编号、切片与 FEC 之前去掉 CBR 填充。缓存、节奏和流量统计
                        // 都只计入实际要发送的数据。纯填充不应消耗帧号或标记画面已恢复。
                        nal_stats.strip_filler(active_profile.codec, &mut frame.data);
                        if frame.data.is_empty() {
                            continue;
                        }
                        capture_confirmed = true;
                        dead_starts = 0;
                        frame_since_start = true;
                        let now = Instant::now();
                        last_frame_at = now;
                        video.frame(now);
                        if failures > 0 && now.saturating_duration_since(started_at) >= Duration::from_secs(5) {
                            failures = 0;
                        }
                        frame_id = frame_id.wrapping_add(1).max(1);
                        timing_samples.push((frame.capture_us, frame.encode_us));

                        // 秒末的窗口值会漏掉短暂收缩。每帧入队前取样，观察上批数据
                        // 还剩多少在 Quinn 内部等待，和应用层节拍器的 backlog 分开记。
                        if diag::enabled() {
                            min_cwnd = min_cwnd.min(conn.stats().path.cwnd);
                            let queued = quic_queued(&conn);
                            peak_quic_queue = peak_quic_queue.max(queued);
                        }

                        // 每帧都按连接当前允许的大小切：路径 MTU 变小后下一帧就跟着变小
                        if let Some(max_payload) = video_payload_size(conn.max_datagram_size()) {
                            // 按主机单调时钟减去采集、编码耗时算出采集时间戳，供时钟同步计算单程延迟
                            let host_capture_ts_us = clock.now_us().saturating_sub(u64::from(frame.capture_us) + u64::from(frame.encode_us));
                            let packets = packetize_bytes(
                                frame_id,
                                host_capture_ts_us,
                                active_profile.codec,
                                frame.is_keyframe,
                                frame.data.clone(),
                                max_payload,
                                redundancy.plan(now, frame.is_keyframe, client_caps.whole_frame_fec, latency_mode),
                                &mut seq,
                            );
                            let (shards, fecs) = match packets {
                                Ok(packets) => packets,
                                Err(err) => {
                                    diag::warn!("host: cannot packetize frame {frame_id}: {err:#}");
                                    if frame.is_keyframe {
                                        oversized_idrs += 1;
                                        if oversized_idrs >= 2 {
                                            oversized_idrs = 0;
                                            let Some(&height) = stream_proto::profile::SUPPORTED_HEIGHTS.iter().rev()
                                                .find(|&&h| h < active_profile.height) else {
                                                conn.close(0u32.into(), &stream_proto::host_ended_reason("video-frame-too-large"));
                                                break;
                                            };
                                            active_profile.height = height;
                                            rate.set_ceiling(active_profile.target_bitrate_kbps(config.bitrate_override_kbps), now);
                                            slot.stop();
                                            summary.rebuild_count += 1;
                                            rebuild_at = Some(now);
                                            diag::warn!("host: reducing video to {height}p for current datagram limit");
                                        }
                                    }
                                    keyframe_pending = true;
                                    continue;
                                }
                            };
                            if frame.is_keyframe { oversized_idrs = 0; }
                            let count = shards.len() + fecs.len();
                            let Ok(permits) = pacer.try_reserve_many(count) else {
                                pace_stale.fetch_add(count as u64, Ordering::Relaxed);
                                pace_stale_primary.fetch_add(count as u64, Ordering::Relaxed);
                                keyframe_pending = true;
                                continue;
                            };
                            // 统计首发视频和冗余包。只改发包间隔，编码码率、丢弃期限和帧率保持不变。
                            let incoming = frame.data.len() as u64 + fecs.len() as u64 * max_payload as u64;
                            let speed = update_pace(rate.current_kbps(), &rate, input_rate, latency_mode, incoming);
                            peak_pace = peak_pace.max(speed);
                            report_peak = report_peak.max(speed);
                            let mut cache = send_cache.lock().unwrap_or_else(|e| e.into_inner());
                            let packets = shards.iter().filter_map(|s| s.encode().ok()).chain(fecs.iter().map(|f| f.encode()));
                            for (permit, packet) in permits.zip(packets) {
                                pace_queued.fetch_add(packet.len() as u64, Ordering::Relaxed);
                                // 单次关键帧已计入积压，不能再据此抬高后续普通帧的持续发送速率。
                                if !smooth_bursts || !frame.is_keyframe {
                                    video_queued.fetch_add(packet.len() as u64, Ordering::Relaxed);
                                }
                                permit.send((now, packet, true));
                            }
                            cache.insert(frame_id, shards, now);
                            drop(cache);
                            gate.frame_queued.notify_one();
                        } else {
                            diag::warn!("host: connection datagram limit {:?} too small for video", conn.max_datagram_size());
                            conn.close(0u32.into(), &stream_proto::host_ended_reason("video-mtu-too-small"));
                            break;
                        }
                        summary.frames_sent += 1;
                        stat_frames += 1;
                        stat_bytes += frame.data.len() as u64;
                        stat_keyframes += u64::from(frame.is_keyframe);
                        if frame.is_keyframe {
                            frames_since_key = 0;
                        } else if smooth_bursts && let Some(limit) = factory.wan_refresh_after_frames(active_profile.codec) {
                            frames_since_key = frames_since_key.saturating_add(1);
                            if frames_since_key == limit {
                                keyframe_pending = true;
                            }
                        }
                        if let Some(limit) = config.max_frames
                            && summary.frames_sent >= limit
                        {
                            break;
                        }
                    }
                    Some(PipelineEvent::Error { source, message }) => {
                        diag::warn!("host: pipeline error [{source}]: {message}");
                        if !factory.retry_capture_errors() {
                            conn.close(0u32.into(), &stream_proto::host_ended_reason("capture-stopped"));
                            break;
                        }
                        video.failed();
                        let mut switched = false;
                        if !frame_since_start
                            && !capture_fault(&source, &message)
                            && let Some(next) = note_dead_start(&mut dead_starts, &running_encoder, &mut given_up_encoders, &host_caps.encoders, active_profile.codec, factory.as_ref())
                        {
                            active_encoder = Some(next);
                            switched = true;
                        }
                        slot.stop();
                        summary.rebuild_count += 1;
                        if switched {
                            // 换了编码器就马上重建，不按上一个编码器的失败次数退避
                            failures = 0;
                            rebuild_at = Some(Instant::now());
                        } else if config.capture_api == CaptureApi::Auto
                            && config.source == CaptureSource::Desktop
                            && active_api == CaptureApi::Wgc
                            && !capture_confirmed
                            && CAPTURE_STAGES.contains(&source.as_str())
                        {
                            active_api = CaptureApi::Dxgi;
                            summary.fell_back_to_dxgi = true;
                            rebuild_at = Some(Instant::now());
                        } else {
                            failures += 1;
                            let delay_ms = (500u64 << (failures - 1).min(4)).min(5000);
                            rebuild_at = Some(Instant::now() + Duration::from_millis(delay_ms));
                        }
                    }
                    Some(PipelineEvent::Eos) => {
                        if !factory.retry_capture_errors() {
                            conn.close(0u32.into(), &stream_proto::host_ended_reason("capture-ended"));
                            break;
                        }
                        video.failed();
                        diag::warn!("host: capture pipeline ended (EOS), rebuilding");
                        if !frame_since_start
                            && let Some(next) = note_dead_start(&mut dead_starts, &running_encoder, &mut given_up_encoders, &host_caps.encoders, active_profile.codec, factory.as_ref())
                        {
                            active_encoder = Some(next);
                            // 上一个编码器攒下的退避次数不算给它
                            failures = 0;
                        }
                        slot.stop();
                        if config.max_frames.is_some() {
                            break;
                        }
                        rebuild_at = Some(Instant::now() + Duration::from_millis(500));
                    }
                    None => {
                        if !factory.retry_capture_errors() {
                            conn.close(0u32.into(), &stream_proto::host_ended_reason("capture-closed"));
                            break;
                        }
                        video.failed();
                        slot.stop();
                        rebuild_at = Some(Instant::now() + Duration::from_millis(500));
                    }
                }
            }

            exit = &mut pacer_task, if !pacer_done => {
                pacer_done = true;
                // 节拍器只在发送失败（连接断了、对端不收数据报）时自己退出：视频再也发不出去，结束会话，
                // 不能留着一个永远黑屏的会话
                let why = match exit {
                    Ok(PacerExit::Failed(err)) => err.to_string(),
                    Ok(PacerExit::Closed) => "channel closed".to_string(),
                    Err(err) => format!("task failed: {err}"),
                };
                diag::warn!("host: video pacer exited ({why}), ending session");
                break;
            }

            _ = tick_100ms.tick() => {
                loop_watch.tick();
                loop_watch.enter("periodic check");
                note_interruption(&mut interruptions, &conn, &gate);
                if let Some(initial) = wan_start {
                    let total = rtx_count.load(Ordering::Relaxed);
                    let repairs = total.saturating_sub(last_repair_count);
                    last_repair_count = total;
                    if let Some(p) = slot.pipeline.as_ref()
                        && let Some(kbps) = rate.back_off_for_repairs(repairs, initial, last_keyframe_at, Instant::now())
                    {
                        diag::log!("host: reducing bitrate after {repairs} repairs, target {kbps} kbps");
                        if let Err(err) = p.set_bitrate_kbps(kbps) {
                            diag::warn!("host: changing startup bitrate failed: {err:#}");
                        }
                        input_mark = (Instant::now(), video_queued.load(Ordering::Relaxed));
                        input_rate = input_rate.min(f64::from(kbps) * 125.);
                        update_pace(kbps, &rate, input_rate, latency_mode, 0);
                    }
                }
                if config.idle_timeout.is_some_and(|limit| activity.idle() >= limit) {
                    diag::log!("host: disconnecting idle controller after {:?}", activity.idle());
                    conn.close(0u32.into(), &stream_proto::host_ended_reason("idle-timeout"));
                    break;
                }
                let hb_age = heartbeat_age();
                if streaming && hb_age >= config.heartbeat_timeout {
                    video = Default::default();
                    diag::warn!("host: no heartbeat for {:?}, pausing stream", hb_age);
                    streaming = false;
                    paused_by_timeout = true;
                    summary.heartbeat_pauses += 1;
                    slot.stop();
                    rebuild_at = None;
                    send_cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
                    continue;
                }
                if !streaming && paused_by_timeout && hb_age < config.heartbeat_timeout {
                    // 控制端只发一次 StartStream：心跳恢复后主机自己恢复推流，避免永久黑屏
                    diag::warn!("host: heartbeat resumed, restarting stream");
                    streaming = true;
                    paused_by_timeout = false;
                    rebuild_at = Some(Instant::now());
                    continue;
                }
                // 节拍器丢了超大的包：控制端那一帧补不齐，补一个关键帧（照样受冷却限制）
                if pace_keyframe_needed.swap(false, Ordering::Relaxed) && streaming {
                    keyframe_pending = true;
                }
                if streaming && slot.is_running() && config.source == CaptureSource::Desktop
                    && last_frame_at.elapsed() >= config.stall_timeout
                {
                    if !factory.retry_capture_errors() {
                        diag::warn!("host: desktop capture stalled, ending session");
                        conn.close(0u32.into(), &stream_proto::host_ended_reason("capture-stalled"));
                        break;
                    }
                    video.failed();
                    diag::warn!("host: desktop capture stalled for {:?}, rebuilding pipeline", config.stall_timeout);
                    let captured = slot.pipeline.as_ref().is_some_and(|p| p.captured());
                    slot.stop();
                    summary.rebuild_count += 1;
                    if !frame_since_start && config.capture_api == CaptureApi::Auto && active_api == CaptureApi::Wgc {
                        active_api = CaptureApi::Dxgi;
                        summary.fell_back_to_dxgi = true;
                        failures = 0;
                        rebuild_at = Some(Instant::now());
                        continue;
                    }
                    if !frame_since_start
                        && captured
                        && let Some(next) = note_dead_start(&mut dead_starts, &running_encoder, &mut given_up_encoders, &host_caps.encoders, active_profile.codec, factory.as_ref())
                    {
                        active_encoder = Some(next);
                        failures = 0;
                        rebuild_at = Some(Instant::now());
                        continue;
                    }
                    failures += 1;
                    let delay_ms = (500u64 << (failures - 1).min(4)).min(5000);
                    rebuild_at = Some(Instant::now() + Duration::from_millis(delay_ms));
                    continue;
                }
            }

            _ = tick_layout.tick() => {
                loop_watch.enter("layout check");
                if config.source == CaptureSource::Desktop {
                    let cur = factory.display_layout_fingerprint();
                    let changed = last_layout.as_ref().is_some_and(|prev| *prev != cur);
                    // 不推流时也更新基线，避免重新开流后误判一次布局变化
                    last_layout = Some(cur);
                    if changed {
                        // 显示器插拔后原序号可能失效；同时把最新列表推给控制端刷新菜单
                        active_monitor = resolve_monitor(factory.as_ref(), active_monitor);
                        positions.refresh();
                        let _ = write_control(
                            &mut ctrl_tx,
                            &ControlMessage::HostState {
                                monitors: factory.enumerate_monitors(),
                                active_monitor,
                                active_profile,
                                capabilities: host_caps.clone(),
                            },
                        )
                        .await;
                        // 显示器插拔、换主屏后同样重新判断采集方式（见 SetMonitor）
                        active_api = initial_api;
                        capture_confirmed = false;
                        if streaming {
                            slot.stop();
                            (dead_starts, failures) = (0, 0);
                            summary.rebuild_count += 1;
                            rebuild_at = Some(Instant::now() + config.layout_settle_delay);
                        }
                    }
                }
            }

            Some(frame) = audio_rx.recv(), if streaming && audio_capture.0.is_some() => {
                loop_watch.enter("audio");
                let pkt = AudioPacket { seq: audio_seq, payload: frame };
                audio_seq = audio_seq.wrapping_add(1);
                let data = pkt.encode();
                let now = Instant::now();
                let copies = redundancy.audio_copies(now);
                if copies > 0 {
                    let due = now + audio_copy_gap(latency_mode);
                    let at = audio_copies.partition_point(|c| c.0 <= due);
                    audio_copies.insert(at, (due, data.clone(), copies));
                }
                if conn.send_datagram(data).is_ok() {
                    summary.audio_packets_sent += 1;
                }
            }

            _ = tokio::time::sleep_until(audio_copies.front().map_or_else(Instant::now, |c| c.0).into()), if !audio_copies.is_empty() => {
                loop_watch.enter("audio copy");
                if let Some((due, data, left)) = audio_copies.pop_front()
                    && streaming && audio_capture.0.is_some()
                {
                    if left > 1 {
                        let next = due + audio_copy_gap(latency_mode);
                        let at = audio_copies.partition_point(|c| c.0 <= next);
                        audio_copies.insert(at, (next, data.clone(), left - 1));
                    }
                    // 循环被别的事耽搁太久，控制端早已放弃这一包
                    if due.elapsed() < AUDIO_COPY_GAP * 3 {
                        let _ = conn.send_datagram(data);
                    }
                }
            }

            Some(msg) = positions.next(active_monitor, last_layout.as_deref().unwrap_or_default()),
                if cursor_position && streaming && cursor_watch.is_some() && !control_active.load(Ordering::Acquire) => {
                loop_watch.enter("cursor position");
                if write_control(&mut ctrl_tx, &msg).await.is_err() {
                    break;
                }
                summary.cursor_updates_sent += 1;
            }

            Some(update) = cursor_rx.recv(), if streaming && cursor_watch.is_some() => {
                loop_watch.enter("cursor shape");
                // 切回内嵌模式后，监视线程可能还有残留的更新，丢掉
                if !cursor_embedded {
                    let msg = match update {
                        CursorUpdate::Shape(shape) => shape.to_message(),
                        CursorUpdate::Visible(visible) => ControlMessage::CursorVisible { visible },
                    };
                    let _ = write_control(&mut ctrl_tx, &msg).await;
                    summary.cursor_updates_sent += 1;
                }
            }

            _ = tick_stats.tick() => {
                loop_watch.enter("stats");
                if diag::enabled() && stat_at.elapsed() >= Duration::from_secs(1) {
                    let secs = stat_at.elapsed().as_secs_f64();
                    let path = conn.stats().path;
                    let backlog = backlog_bytes();
                    let backlog_ms = backlog as f64 * 1000.0 / pace_rate.load(Ordering::Relaxed).max(1) as f64;
                    diag::log!(
                        "host: stats send_fps={:.0} tx_mbps={:.2} enc_kbps={} ceiling_kbps={} link_est_kbps={} pace_mbps={:.1} backlog_ms={backlog_ms:.0} peak_pace_mbps={:.1} max_wait_ms={:.1} stale_drop={} too_large={} keyframes={stat_keyframes} kf_req={stat_kf_requests} rtx_total={} link_rtt_ms={:.1} cwnd={} link_lost={}/{} congestion={} streaming={streaming} encoder={} raw_mbps={:.2} filler_mbps={:.2} nal_bytes={nal_stats} cwnd_min={} quic_queue_peak_bytes={peak_quic_queue} held_ms={} fec_group={}{}",
                        stat_frames as f64 / secs,
                        stat_bytes as f64 * 8.0 / 1e6 / secs,
                        rate.current_kbps(),
                        rate.ceiling_kbps(),
                        rate.capacity_kbps().map_or("-".to_string(), |c| c.to_string()),
                        pace_rate.load(Ordering::Relaxed) as f64 * 8.0 / 1e6,
                        std::mem::take(&mut peak_pace) as f64 * 8.0 / 1e6,
                        pace_wait.swap(0, Ordering::Relaxed) as f64 / 1000.,
                        pace_stale.load(Ordering::Relaxed),
                        pace_too_large.load(Ordering::Relaxed),
                        rtx_count.load(Ordering::Relaxed),
                        path.rtt.as_secs_f64() * 1000.0,
                        path.cwnd,
                        path.lost_packets,
                        path.sent_packets,
                        path.congestion_events,
                        running_encoder.as_deref().unwrap_or("-"),
                        nal_stats.raw_bytes as f64 * 8.0 / 1e6 / secs,
                        nal_stats.filler_bytes as f64 * 8.0 / 1e6 / secs,
                        min_cwnd.min(path.cwnd),
                        gate.gate().map_or(0, |g| g.take_blocked().as_millis()),
                        redundancy.plan(Instant::now(), false, client_caps.whole_frame_fec, latency_mode).group_size,
                        if client_caps.whole_frame_fec { "" } else { "(xor)" },
                    );
                    (min_cwnd, peak_quic_queue) = (u64::MAX, 0);
                    nal_stats = crate::NalStats::default();
                    (stat_frames, stat_bytes, stat_keyframes, stat_kf_requests) = (0, 0, 0, 0);
                    stat_at = Instant::now();
                }
                if streaming && let Some(p) = slot.pipeline.as_ref() && !timing_samples.is_empty() {
                    let mut caps: Vec<u32> = timing_samples.iter().map(|s| s.0).collect();
                    let mut encs: Vec<u32> = timing_samples.iter().map(|s| s.1).collect();
                    caps.sort_unstable();
                    encs.sort_unstable();
                    let capture_us = caps[caps.len() / 2];
                    let encode_us = encs[encs.len() / 2];
                    timing_samples.clear();
                    let (mark_at, mark_bytes) = input_mark;
                    let queued = video_queued.load(Ordering::Relaxed);
                    let secs = mark_at.elapsed().as_secs_f64().max(if smooth_bursts { 0.25 } else { 0.05 });
                    let sample = queued.saturating_sub(mark_bytes) as f64 / secs;
                    input_rate = if smooth_bursts {
                        // 运动开始时立即跟上，结束时平滑回落。
                        sample.max((input_rate + sample) * 0.5)
                    } else if input_rate == 0.0 { sample } else { input_rate * 0.7 + sample * 0.3 };
                    input_mark = (Instant::now(), queued);
                    if let Some(kbps) = rate.advance_ramp(Instant::now(), false)
                        && let Err(err) = p.set_bitrate_kbps(kbps)
                    {
                        diag::warn!("host: increasing startup bitrate failed: {err:#}");
                    }
                    update_pace(p.current_bitrate_kbps(), &rate, input_rate, latency_mode, 0);
                    let msg = ControlMessage::HostStats {
                        capture_us,
                        encode_us,
                        bitrate_kbps: p.current_bitrate_kbps(),
                        profile: active_profile,
                        encoder: p.encoder_id(),
                        selected_encoder: active_encoder.clone(),
                        bandwidth_limited: rate.bandwidth_limited(Instant::now()),
                    };
                    if write_control(&mut ctrl_tx, &msg).await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    // Do not keep injecting input or renew the session during driver teardown.
    drop(watchdog);
    drop(ctrl_reader);
    if let Some(task) = input_task {
        task.abort();
        let _ = task.await;
    }
    slot.stop();
    if wait_for_driver(restart_at, slot.wait_teardowns()).await.is_none() {
        diag::warn!("host: final video pipeline teardown timed out, requesting a fresh agent");
        video_failed = true;
    }
    if video_failed {
        summary.restart_for_video = restart_at.is_some_and(|at| Instant::now() >= at);
        let failure = if summary.restart_for_video {
            stream_proto::VideoFailure::Restarting
        } else {
            stream_proto::VideoFailure::Unavailable
        };
        diag::warn!("host: ending session after video failure ({failure:?})");
        conn.close(0u32.into(), failure.reason());
    }
    dgram_task.abort();
    let _ = dgram_task.await;
    // 发送端全部放掉后，节拍器把队列里还没过期的包发完就自己结束；等不到就中止（_pacer_guard）
    drop(pacer);
    if !pacer_done {
        let _ = tokio::time::timeout(PACE_MAX_QUEUE_AGE * 2, &mut pacer_task).await;
    }
    summary.rtx_packets_sent = rtx_count.load(Ordering::Relaxed);
    summary.input_events = input_count.load(Ordering::Relaxed);
    summary.loop_blocked = loop_watch.blocked;
    summary.loop_unscheduled = loop_watch.unscheduled;
    diag::log!("host: session end {summary:?}");
    Ok(summary)
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_errors_before_the_encoder_count_as_capture_faults() {
        assert!(capture_fault("capture", "Couldn't configure capture object"));
        for stage in ["convert", "convert2", "convert3"] {
            assert!(capture_fault(stage, "device removed"));
            assert!(capture_start_fault(&format!("启动采集管线失败: StateChangeError ({stage}: device removed)")));
        }
        assert!(!capture_fault("encoder", "Failed to open session"));
        assert!(!capture_fault("capture", "Internal data stream error. (streaming stopped, reason not-negotiated (-4))"));
        assert!(!capture_start_fault("启动采集管线失败: StateChangeError (capture: Failed to prepare capture object (Try run the application on the integrated GPU))"));
        assert!(capture_start_fault("启动采集管线失败: StateChangeError (capture: Could not create item)"));
        assert!(!capture_start_fault("启动采集管线失败: StateChangeError (encoder: Failed to open encoder)"));
    }

    #[test]
    fn dead_encoder_is_replaced_after_three_starts() {
        let enc = |id: &str, codecs: Vec<Codec>| stream_proto::EncoderOption { id: id.into(), label: id.into(), codecs };
        let encoders = vec![enc("nvenc:0", vec![Codec::H264, Codec::Hevc]), enc("qsv:0", vec![Codec::H264, Codec::Hevc])];
        let (mut dead, mut given_up) = (0, Vec::new());
        let factory = MockFactory::default();
        let running = Some("nvenc:0".to_string());
        assert_eq!(super::note_dead_start(&mut dead, &running, &mut given_up, &encoders, Codec::Hevc, &factory), None);
        assert_eq!(super::note_dead_start(&mut dead, &running, &mut given_up, &encoders, Codec::Hevc, &factory), None);
        assert_eq!(super::note_dead_start(&mut dead, &running, &mut given_up, &encoders, Codec::Hevc, &factory).as_deref(), Some("qsv:0"));
        // 换上的也起不来：没有别的可换了，就一直重试
        let running = Some("qsv:0".to_string());
        for _ in 0..3 {
            assert_eq!(super::note_dead_start(&mut dead, &running, &mut given_up, &encoders, Codec::Hevc, &factory), None);
        }
    }

    /// 假的数据报出口：超过 `limit` 字节报 TooLarge，`lost` 为真时一律报连接已断。
    struct FakeSink {
        limit: usize,
        lost: bool,
        sent: Arc<Mutex<Vec<usize>>>,
    }

    impl DatagramSink for FakeSink {
        fn send(&self, packet: bytes::Bytes) -> Result<(), quinn::SendDatagramError> {
            if self.lost {
                return Err(quinn::SendDatagramError::ConnectionLost(quinn::ConnectionError::LocallyClosed));
            }
            if packet.len() > self.limit {
                return Err(quinn::SendDatagramError::TooLarge);
            }
            self.sent.lock().unwrap().push(packet.len());
            Ok(())
        }
    }

    #[allow(clippy::type_complexity)] // 仅此一处用到，不值得单独起类型别名
    fn fake_pacer(limit: usize, lost: bool) -> (mpsc::Sender<PacedPacket>, JoinHandle<PacerExit>, PacerCounters, Arc<Mutex<Vec<usize>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let counters = PacerCounters::default();
        let rate = Arc::new(AtomicU64::new(100_000_000));
        let (tx, _, task) = spawn_pacer(FakeSink { limit, lost, sent: sent.clone() }, rate, counters.clone(), false);
        (tx, task, counters, sent)
    }

    #[test]
    fn delayed_timer_keeps_credit_for_more_than_one_packet() {
        let rate = 9_000_000.;
        let mut tokens = refill(0., Duration::from_micros(15_625), rate);
        for _ in 0..120 {
            assert!(tokens >= 1150.);
            tokens = refill(tokens - 1150., Duration::ZERO, rate);
        }
        assert!(refill(tokens, Duration::from_secs(2), rate) <= 180_000.);
        assert!(refill(0., Duration::from_secs(2), 50_000_000.) <= PACE_BURST_BYTES);
        assert!(refill(150_000., Duration::ZERO, 1_000_000.) <= 20_000.);
    }

    #[test]
    fn wan_smooths_the_whole_refresh_and_tracks_subsequent_motion() {
        let base = pace_rate_for(24_000);
        assert_eq!(idle_credit(base as f64, true), 8192.);
        assert_eq!(idle_credit(base as f64, false), IDLE_BURST);
        assert_eq!(wan_pace(base, 150_000, 0.), 1_200_000);
        assert_eq!(wan_pace(base, 25_000, 50_000.), 600_000);
        assert_eq!(wan_pace(base, 320_000, 0.), 2_560_000);
        assert_eq!(wan_pace(base, 10_000, 3_000_000.), 3_540_000);
        assert_eq!(wan_pace(base, 2_000_000, 0.), base);
        assert_eq!(wan_pace(600_000, 90_000, 0.), 600_000);
    }

    #[tokio::test]
    async fn wan_prioritizes_bounded_repairs_without_starving_new_packets() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sink = FakeSink { limit: 1200, lost: false, sent: sent.clone() };
        let counters = PacerCounters::default();
        let (tx, repair, task) = spawn_pacer(sink, Arc::new(AtomicU64::new(1_000_000)), counters.clone(), true);
        let now = Instant::now();
        // 当前线程的任务在第一次 await 后才开始，先同时排入两类数据报。
        for len in [100, 101, 102] {
            tx.try_send((now, vec![0; len].into(), true)).unwrap();
        }
        for i in 0..WAN_RTX_QUEUE_PACKETS {
            repair.try_send((now, vec![0; 200 + i].into(), false)).unwrap();
        }
        assert!(repair.try_reserve().is_err());
        drop((tx, repair));
        assert!(matches!(task.await.unwrap(), PacerExit::Closed));
        let packets = sent.lock().unwrap();
        assert_eq!(&packets[..6], &[200, 100, 201, 101, 202, 102]);
        assert_eq!(packets.len(), 3 + WAN_RTX_QUEUE_PACKETS);
        assert_eq!(counters.sent_bytes.load(Ordering::Relaxed), packets.iter().sum::<usize>() as u64);
    }

    #[tokio::test]
    async fn ordinary_pacer_keeps_fifo_order_for_retransmissions() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sink = FakeSink { limit: 1200, lost: false, sent: sent.clone() };
        let (tx, repair, task) = spawn_pacer(sink, Arc::new(AtomicU64::new(1_000_000)), PacerCounters::default(), false);
        assert!(tx.same_channel(&repair));
        let now = Instant::now();
        tx.try_send((now, vec![0; 100].into(), true)).unwrap();
        repair.try_send((now, vec![0; 200].into(), false)).unwrap();
        drop((tx, repair));
        assert!(matches!(task.await.unwrap(), PacerExit::Closed));
        assert_eq!(*sent.lock().unwrap(), [100, 200]);
    }

    #[tokio::test]
    async fn sparse_feedback_and_next_idr_fit_the_send_deadline() {
        let now = Instant::now();
        let mut control = RateController::new(16_213, now);
        control.on_report(now, 22, 8, 0, 324, 30_720);
        let base = pace_rate_limited(control.current_kbps(), &control, 0., LatencyMode::LowLatency);
        let rate = Arc::new(AtomicU64::new(wan_pace(base, 150_000, 0.)));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let counters = PacerCounters::default();
        let sink = FakeSink { limit: 1200, lost: false, sent: sent.clone() };
        let (tx, _, task) = spawn_pacer(sink, rate, counters.clone(), true);
        let queued_at = Instant::now();
        for _ in 0..125 {
            tx.try_send((queued_at, Bytes::from(vec![0; 1200]), true)).unwrap();
        }
        drop(tx);
        let exit = tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
        assert!(matches!(exit, PacerExit::Closed));
        assert_eq!(sent.lock().unwrap().len(), 125);
        assert_eq!(counters.stale_dropped.load(Ordering::Relaxed), 0);
        let wait = counters.max_wait_us.load(Ordering::Relaxed);
        assert!(wait > 80_000 && wait <= PACE_MAX_QUEUE_AGE.as_micros() as u64, "{wait} us");
    }

    /// 能在编码前拦住新画面时，窄线路上的大关键帧要完整发完，不能在 250 ms 处截断。
    #[tokio::test]
    async fn gated_pipeline_sends_a_whole_keyframe_over_a_slow_link() {
        for gated in [false, true] {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let counters = PacerCounters::default();
            counters.gated.store(gated, Ordering::Relaxed);
            let sink = FakeSink { limit: 1200, lost: false, sent: sent.clone() };
            // 1 MB/s 发 400 KB
            let (tx, _, task) = spawn_pacer(sink, Arc::new(AtomicU64::new(1_000_000)), counters.clone(), false);
            let now = Instant::now();
            for _ in 0..333 {
                tx.try_send((now, Bytes::from(vec![0; 1200]), true)).unwrap();
            }
            drop(tx);
            tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
            let whole = sent.lock().unwrap().len() == 333;
            assert_eq!(whole, gated);
            assert_eq!(counters.stale_dropped.load(Ordering::Relaxed) == 0, gated);
        }
    }

    #[test]
    fn backlog_drains_only_on_healthy_local_links() {
        let now = Instant::now();
        let mut rate = RateController::new(48_000, now);
        let local = is_local_ip("::ffff:192.168.1.1".parse().unwrap());
        assert!(may_drain(local, &rate, LatencyMode::LowLatency));
        assert!(!may_drain(local, &rate, LatencyMode::Smooth));
        for ip in ["8.8.8.8", "2001:db8::1"] {
            assert!(!may_drain(is_local_ip(ip.parse().unwrap()), &rate, LatencyMode::LowLatency));
        }
        rate.on_report(now, 900, 100, 0, 30_000, 72_000);
        assert!(!may_drain(local, &rate, LatencyMode::LowLatency));
    }

    #[test]
    fn large_frame_respects_window_rtt_and_quic_queue() {
        let base = pace_rate_for(48_000);
        let ms = Duration::from_millis(1);
        assert_eq!(drain_rate(base, 100_000, ms, 100_000, 0), base);
        assert_eq!(drain_rate(base, 2_000_000, ms, 100_000, 0), 30_000_000);
        assert_eq!(drain_rate(base, 2_000_000, ms, 20_000, 0), 15_000_000);
        assert_eq!(drain_rate(base, 2_000_000, ms, 8_000, 0), base);
        assert_eq!(drain_rate(base, 2_000_000, ms * 12, 100_000, 0), base);
        assert_eq!(drain_rate(base, 2_000_000, ms, 100_000, 200_000), base);
    }

    #[tokio::test]
    async fn pacer_drops_too_large_packet_and_keeps_sending() {
        let (tx, task, counters, sent) = fake_pacer(1000, false);
        let pkt = |len: usize| (Instant::now(), Bytes::from(vec![0u8; len]), true);
        tx.try_send(pkt(500)).unwrap();
        // 路径 MTU 变小了：这个包超限
        tx.try_send(pkt(1200)).unwrap();
        tx.try_send(pkt(600)).unwrap();
        // 以前遇到 TooLarge 任务就退出，之后的包全发不出去
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!task.is_finished(), "pacer must survive TooLarge");
        tx.try_send(pkt(700)).unwrap();
        drop(tx);
        let exit = tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
        assert!(matches!(exit, PacerExit::Closed));
        assert_eq!(*sent.lock().unwrap(), vec![500, 600, 700]);
        assert_eq!(counters.too_large.load(Ordering::Relaxed), 1);
        // 超限丢掉的首发包是主机自己丢的，不算线路丢包
        assert_eq!(counters.stale_primary.load(Ordering::Relaxed), 1);
        assert!(counters.keyframe_needed.load(Ordering::Relaxed), "a keyframe must be requested");
    }

    #[tokio::test]
    async fn pacer_reports_fatal_send_errors() {
        let (tx, task, _, sent) = fake_pacer(1000, true);
        tx.try_send((Instant::now(), Bytes::from_static(b"x"), true)).unwrap();
        // 发送端还在，任务也要自己结束并报告原因，会话循环据此结束会话
        let exit = tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
        assert!(matches!(exit, PacerExit::Failed(quinn::SendDatagramError::ConnectionLost(_))));
        assert!(sent.lock().unwrap().is_empty());
        assert!(tx.try_send((Instant::now(), Bytes::from_static(b"x"), true)).is_err());
    }

    #[test]
    fn video_payload_never_exceeds_connection_limit() {
        assert_eq!(video_payload_size(Some(1200)), Some(1120));
        assert_eq!(video_payload_size(Some(1000)), Some(1000 - VIDEO_HEADER_LEN));
        // 以前 clamp(256, 1120) 把它抬到 256，加上包头 284 字节，超过连接允许的 200
        assert_eq!(video_payload_size(Some(200)), Some(200 - VIDEO_HEADER_LEN));
        for max in [VIDEO_HEADER_LEN + MIN_VIDEO_PAYLOAD, 300, 1100, 1500, 65_000] {
            let payload = video_payload_size(Some(max)).unwrap();
            assert!(payload + VIDEO_HEADER_LEN <= max, "{max}: {payload}");
        }
        // 连最小分片都放不下：不发
        assert_eq!(video_payload_size(Some(VIDEO_HEADER_LEN + MIN_VIDEO_PAYLOAD - 1)), None);
        assert_eq!(video_payload_size(Some(10)), None);
        assert_eq!(video_payload_size(None), Some(MAX_VIDEO_PAYLOAD));
    }

    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use bytes::Bytes;
    use crate::EncodedFrame;
    use stream_proto::{
        MonitorInfo,
        control::PROTOCOL_VERSION,
        datagram::ClockPing,
        quic::{LanServer, connect_lan},
    };

    use super::*;

    struct MockPipeline {
        bitrate: Arc<std::sync::atomic::AtomicU32>,
        keyframes: Arc<AtomicUsize>,
        cursor_embedded: Arc<Mutex<Vec<bool>>>,
        encoder_id: Option<String>,
        captured: bool,
        emitted: Arc<AtomicUsize>,
        crash_at_frame: Arc<AtomicUsize>,
    }

    impl VideoPipeline for MockPipeline {
        fn encoder_id(&self) -> Option<String> {
            self.encoder_id.clone()
        }

        fn captured(&self) -> bool {
            self.captured
        }

        fn update_profile(
            &self,
            profile: VideoProfile,
            bitrate_override_kbps: Option<u32>,
            _max_qp_override: Option<i32>,
            _keyframe_interval_secs: u32,
        ) -> Result<()> {
            self.bitrate
                .store(profile.target_bitrate_kbps(bitrate_override_kbps), Ordering::Relaxed);
            Ok(())
        }

        fn force_keyframe(&self) -> Result<()> {
            self.keyframes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn set_bitrate_kbps(&self, kbps: u32) -> Result<()> {
            self.bitrate.store(kbps, Ordering::Relaxed);
            Ok(())
        }

        fn current_bitrate_kbps(&self) -> u32 {
            let at = self.crash_at_frame.load(Ordering::Relaxed);
            if at > 0 && self.emitted.load(Ordering::Relaxed) >= at {
                self.crash_at_frame.store(0, Ordering::Relaxed);
                panic!("simulated capture crash at frame {at}");
            }
            self.bitrate.load(Ordering::Relaxed)
        }

        fn set_cursor_embedded(&self, embedded: bool) -> Result<()> {
            self.cursor_embedded.lock().unwrap().push(embedded);
            Ok(())
        }
    }

    struct MockInjector {
        #[allow(clippy::type_complexity)] // 仅此一处用到，不值得单独起类型别名
        log: Arc<Mutex<Vec<(Option<InputEvent>, Option<InputTarget>)>>>,
    }

    impl InputInjector for MockInjector {
        fn inject(&mut self, event: InputEvent, target: InputTarget) {
            self.log.lock().unwrap().push((Some(event), Some(target)));
        }

        fn release_all(&mut self) {
            self.log.lock().unwrap().push((None, None));
        }
    }

    #[derive(Default)]
    struct MockFactory {
        /// 空表示只支持 H.264（trait 的默认值）
        codecs: Vec<Codec>,
        #[allow(clippy::type_complexity)] // 仅此一处用到，不值得单独起类型别名
        injected: Arc<Mutex<Vec<(Option<InputEvent>, Option<InputTarget>)>>>,
        /// 管线收到的 set_cursor_embedded 调用，以及每次建管线时配置里的 cursor_embedded
        cursor_embedded: Arc<Mutex<Vec<bool>>>,
        created_cursor_embedded: Arc<Mutex<Vec<bool>>>,
        cursor_watchers: Arc<AtomicUsize>,
        cursor_position: Mutex<Option<crate::CursorPositionSender>>,
        audio_generation: AtomicU64,
        audio_starts: AtomicUsize,
        audio_relays: Arc<Mutex<Vec<bool>>>,
        fail_wgc: bool,
        stop_on_failure: bool,
        created: Arc<Mutex<Vec<(CaptureApi, i32, VideoProfile)>>>,
        layout_version: Arc<AtomicUsize>,
        emit_frames: Arc<AtomicBool>,
        initial_frames: Vec<EncodedFrame>,
        keyframes: Arc<AtomicUsize>,
        /// 可选的编码器；第一个是自动选的
        encoder_list: Vec<stream_proto::EncoderOption>,
        /// 这个编码器的管线起来后不出帧、马上报错（模拟 NVENC 打不开会话）
        dead_encoder: Option<String>,
        fail_open: Option<String>,
        adapters_changed: bool,
        blocked_open: Option<Mutex<std::sync::mpsc::Receiver<()>>>,
        /// 用这个编码器时 WGC 采集起不来（模拟双显卡笔记本上以系统服务身份用核显做 WGC 采集）
        wgc_fails_with_encoder: Option<String>,
        /// 这块屏 WGC 采集起不来（模拟系统服务里切到核显驱动的那块屏）
        wgc_fails_on_monitor: Option<i32>,
        created_encoders: Arc<Mutex<Vec<String>>>,
        /// 每次建管线用的（采集方式, 编码器）
        #[allow(clippy::type_complexity)] // 仅此一处用到，不值得单独起类型别名
        created_pairs: Arc<Mutex<Vec<(CaptureApi, Option<String>)>>>,
        /// 接下来几次建管线时采集环节出的故障，每建一次取一个
        capture_faults: Mutex<std::collections::VecDeque<CaptureFault>>,
        /// 这个编码器收得到画面但什么都不出
        silent_encoder: Option<String>,
        /// 按（编码器, 格式）排好的故障，每建一次管线取一个
        #[allow(clippy::type_complexity)] // 仅此一处用到，不值得单独起类型别名
        encoder_faults: Mutex<std::collections::HashMap<(String, Codec), std::collections::VecDeque<EncoderFault>>>,
        /// 第二块屏拔掉了
        unplugged: AtomicBool,
        /// 下一次查显示器布局时崩溃（会话开头就会查一次）
        crash_at_start: AtomicBool,
        /// 出到第几帧时崩溃一次，0 表示不崩
        crash_at_frame: Arc<AtomicUsize>,
        emitted: Arc<AtomicUsize>,
        /// 查一次显示器布局要这么久（在会话循环里调用）
        layout_delay: Duration,
        /// 每次建管线的（编码器, 时刻）
        created_at: Mutex<Vec<(String, Instant)>>,
    }

    #[derive(Debug, Clone, Copy)]
    enum EncoderFault {
        Error,
        Eos,
    }

    #[derive(Debug, Clone, Copy)]
    enum CaptureFault {
        /// 管线起不来
        Open,
        /// 起来之后采集元素报错
        Runtime,
        /// 一帧都采不到
        Stall,
    }

    impl VideoPipelineFactory for MockFactory {
        fn retry_capture_errors(&self) -> bool { !self.stop_on_failure }

        fn supported_codecs(&self) -> Vec<Codec> {
            if self.codecs.is_empty() { vec![Codec::H264] } else { self.codecs.clone() }
        }

        fn enumerate_monitors(&self) -> Vec<MonitorInfo> {
            let mut monitors = vec![
                MonitorInfo {
                    index: 0,
                    name: "Primary".into(),
                    width: 1920,
                    height: 1080,
                    is_primary: true,
                },
                MonitorInfo {
                    index: 1,
                    name: "Second".into(),
                    width: 2560,
                    height: 1440,
                    is_primary: false,
                },
            ];
            if self.unplugged.load(Ordering::Relaxed) {
                monitors.truncate(1);
            }
            monitors
        }

        fn display_layout_fingerprint(&self) -> Vec<(isize, i32, i32, i32, i32)> {
            std::thread::sleep(self.layout_delay);
            assert!(!self.crash_at_start.swap(false, Ordering::Relaxed), "simulated capture crash at start");
            vec![
                (self.layout_version.load(Ordering::Relaxed) as isize, 0, 0, 1920, 1080),
                (2, -2560, -360, 0, 1080),
            ]
        }

        fn encoders(&self) -> Vec<stream_proto::EncoderOption> {
            self.encoder_list.clone()
        }

        fn adapters_changed(&self) -> bool {
            self.adapters_changed
        }

        fn create(
            &self,
            config: &CaptureConfig,
            tx: mpsc::Sender<PipelineEvent>,
        ) -> Result<Box<dyn VideoPipeline>> {
            self.created
                .lock()
                .unwrap()
                .push((config.capture_api, config.monitor_index, config.profile));
            self.created_cursor_embedded.lock().unwrap().push(config.cursor_embedded);
            if let Some(release) = &self.blocked_open {
                let _ = release.lock().unwrap().recv_timeout(Duration::from_secs(15));
                anyhow::bail!("simulated driver call returned");
            }
            if self.fail_wgc && config.capture_api == CaptureApi::Wgc {
                anyhow::bail!("WGC init failed");
            }
            let encoder_id = config.encoder_id.clone().or_else(|| self.encoder_list.first().map(|e| e.id.clone()));
            self.created_pairs.lock().unwrap().push((config.capture_api, encoder_id.clone()));
            if config.capture_api == CaptureApi::Wgc && self.wgc_fails_on_monitor == Some(config.monitor_index) {
                anyhow::bail!("启动采集管线失败: StateChangeError (capture: Could not create item)");
            }
            if config.capture_api == CaptureApi::Wgc && encoder_id.is_some() && encoder_id == self.wgc_fails_with_encoder {
                anyhow::bail!("启动采集管线失败: StateChangeError (capture: Failed to prepare capture object with given configuration)");
            }
            if let Some(id) = &encoder_id {
                self.created_encoders.lock().unwrap().push(id.clone());
                if self.fail_open.as_ref() == Some(id) {
                    anyhow::bail!("StateChangeError (encoder: Failed to open encoder)");
                }
            }
            if let Some(id) = &encoder_id {
                self.created_at.lock().unwrap().push((id.clone(), Instant::now()));
            }
            let encoder_fault = encoder_id.as_ref().and_then(|id| {
                self.encoder_faults.lock().unwrap().get_mut(&(id.clone(), config.profile.codec))?.pop_front()
            });
            if self.unplugged.load(Ordering::Relaxed) && config.monitor_index > 0 {
                anyhow::bail!("显示器序号 {} 不存在", config.monitor_index);
            }
            let fault = self.capture_faults.lock().unwrap().pop_front();
            if matches!(fault, Some(CaptureFault::Open)) {
                anyhow::bail!("启动采集管线失败: StateChangeError (capture: Failed to prepare capture object with given configuration)");
            }
            let pipeline = |encoder_id| {
                Box::new(MockPipeline {
                    captured: !matches!(fault, Some(CaptureFault::Stall)),
                    bitrate: Arc::new(std::sync::atomic::AtomicU32::new(
                        config.profile.target_bitrate_kbps(config.bitrate_override_kbps),
                    )),
                    keyframes: self.keyframes.clone(),
                    cursor_embedded: self.cursor_embedded.clone(),
                    encoder_id,
                    emitted: self.emitted.clone(),
                    crash_at_frame: self.crash_at_frame.clone(),
                })
            };
            if encoder_id.is_some() && encoder_id == self.dead_encoder {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = tx
                        .send(PipelineEvent::Error { source: "encoder".into(), message: "Failed to open session".into() })
                        .await;
                });
                return Ok(pipeline(encoder_id));
            }
            if let Some(kind) = encoder_fault {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = tx
                        .send(match kind {
                            EncoderFault::Error => PipelineEvent::Error { source: "encoder".into(), message: "Failed to open session".into() },
                            EncoderFault::Eos => PipelineEvent::Eos,
                        })
                        .await;
                });
                return Ok(pipeline(encoder_id));
            }
            if matches!(fault, Some(CaptureFault::Runtime)) {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = tx
                        .send(PipelineEvent::Error { source: "capture".into(), message: "Couldn't configure capture object".into() })
                        .await;
                });
                return Ok(pipeline(encoder_id));
            }
            if matches!(fault, Some(CaptureFault::Stall)) || (encoder_id.is_some() && encoder_id == self.silent_encoder) {
                tokio::spawn(async move { tx.closed().await });
                return Ok(pipeline(encoder_id));
            }
            for frame in &self.initial_frames {
                tx.try_send(PipelineEvent::Frame(frame.clone())).unwrap();
            }
            if !self.emit_frames.load(Ordering::Relaxed) {
                // A stalled producer keeps its output channel alive until teardown.
                tokio::spawn(async move { tx.closed().await });
                return Ok(pipeline(encoder_id));
            }
            let emit = self.emit_frames.clone();
            let emitted = self.emitted.clone();
            tokio::spawn(async move {
                let mut i = 0u64;
                while emit.load(Ordering::Relaxed) {
                    if tx
                        .send(PipelineEvent::Frame(EncodedFrame {
                            data: Bytes::from(vec![0xaa; 2000]),
                            is_keyframe: i.is_multiple_of(30),
                            capture_us: 1200,
                            encode_us: 3200,
                        }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    i += 1;
                    emitted.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            });
            Ok(pipeline(encoder_id))
        }

        fn create_input_injector(&self) -> Option<Box<dyn InputInjector>> {
            Some(Box::new(MockInjector { log: self.injected.clone() }))
        }

        fn audio_generation(&self) -> u64 {
            self.audio_generation.load(Ordering::Relaxed)
        }

        fn start_audio_capture(&self, tx: mpsc::Sender<Bytes>, relay_playback: bool) -> Option<Box<dyn Send>> {
            self.audio_relays.lock().unwrap().push(relay_playback);
            self.audio_starts.fetch_add(1, Ordering::Relaxed);
            // 每 10 ms 一帧，直到会话把接收端关掉或句柄被丢弃
            let stop = Arc::new(AtomicBool::new(false));
            struct Guard(Arc<AtomicBool>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
            let task_stop = stop.clone();
            tokio::spawn(async move {
                let mut i = 0u8;
                while !task_stop.load(Ordering::Relaxed) {
                    if tx.send(Bytes::from(vec![i; 120])).await.is_err() {
                        break;
                    }
                    i = i.wrapping_add(1);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
            Some(Box::new(Guard(stop)))
        }

        fn supports_cursor_position(&self) -> bool {
            true
        }

        fn watch_cursor(
            &self,
            tx: mpsc::Sender<CursorUpdate>,
            position: Option<crate::CursorPositionSender>,
        ) -> Option<Box<dyn Send>> {
            struct Guard(Arc<AtomicUsize>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::Relaxed);
                }
            }
            self.cursor_watchers.fetch_add(1, Ordering::Relaxed);
            let shape = stream_proto::CursorShape {
                width: 2,
                height: 1,
                hot_x: 1,
                hot_y: 0,
                scale_percent: 175,
                rgba: vec![1, 2, 3, 255, 4, 5, 6, 0],
                system: None,
            };
            let _ = tx.try_send(CursorUpdate::Shape(shape));
            let _ = tx.try_send(CursorUpdate::Visible(true));
            if let Some(tx) = &position {
                tx.send_replace(Some((123, 456)));
            }
            *self.cursor_position.lock().unwrap() = position;
            Some(Box::new(Guard(self.cursor_watchers.clone())))
        }
    }

    struct TestClient {
        _ep: quinn::Endpoint,
        conn: quinn::Connection,
        tx: quinn::SendStream,
        rx: quinn::RecvStream,
    }

    async fn start(factory: Arc<MockFactory>, cfg: HostSessionConfig) -> (TestClient, JoinHandle<HostSessionSummary>) {
        let (client, host_task, _) = start_with(factory, cfg, Capabilities::default()).await;
        (client, host_task)
    }

    /// 同 `start`，但可以指定控制端的能力，并返回主机报告的能力。
    async fn start_with(
        factory: Arc<MockFactory>,
        cfg: HostSessionConfig,
        client_caps: Capabilities,
    ) -> (TestClient, JoinHandle<HostSessionSummary>, Capabilities) {
        let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let host_task = tokio::spawn(async move {
            let incoming = server.accept().await.unwrap();
            let conn = incoming.await.unwrap();
            run_host_session(conn, factory, cfg).await.unwrap()
        });
        let (ep, conn) = connect_lan(addr).await.unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        write_control(
            &mut tx,
            &ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                role: "client".into(),
                capabilities: client_caps,
                chain: vec![],
                allow_loop: false,
            },
        )
        .await
        .unwrap();
        let ControlMessage::HostState { capabilities, .. } = read_control(&mut rx).await.unwrap() else {
            panic!("主机首条回复应该是 HostState");
        };
        (TestClient { _ep: ep, conn, tx, rx }, host_task, capabilities)
    }

    // The peer stops driving the control protocol, but QUIC's 500ms keepalive
    // continues to acknowledge packets. An idle QUIC timeout cannot reclaim it.
    #[tokio::test]
    async fn silent_controller_cannot_hold_the_host_via_quic_keepalive() {
        let factory = Arc::new(MockFactory::default());
        let injected = factory.injected.clone();
        let (mut c, task) = start(factory, HostSessionConfig::default()).await;
        write_control(&mut c.tx, &ControlMessage::StartStream {
            profile: VideoProfile::default(), monitor_index: -1,
        }).await.unwrap();
        let mut input = c.conn.open_uni().await.unwrap();
        input.write_all(&[STREAM_TAG_INPUT]).await.unwrap();
        let held = InputEvent::Key { hid: 0xE3, down: true };
        input.write_all(&held.encode()).await.unwrap();
        let summary = tokio::time::timeout(Duration::from_secs(14), task)
            .await.expect("silent controller still owns the host").unwrap();
        assert_eq!(summary.heartbeat_pauses, 1);
        assert!(!summary.restart_for_video);
        // The controller never released the key or even closed its input stream.
        assert_eq!(injected.lock().unwrap().first().unwrap().0, Some(held));
        assert_eq!(injected.lock().unwrap().last(), Some(&(None, None)));
        let err = tokio::time::timeout(Duration::from_secs(1), c.conn.closed()).await.unwrap();
        assert!(matches!(err, quinn::ConnectionError::ApplicationClosed(ref close)
            if &close.reason[..] == b"heartbeat timeout"));
    }

    async fn start_stream(c: &mut TestClient, monitor_index: i32) {
        write_control(&mut c.tx, &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index })
            .await
            .unwrap();
    }

    async fn send_input(stream: &mut quinn::SendStream, events: &[InputEvent]) {
        for event in events {
            stream.write_all(&event.encode()).await.unwrap();
        }
    }

    async fn input_stream(conn: &quinn::Connection) -> quinn::SendStream {
        let mut stream = conn.open_uni().await.unwrap();
        stream.write_all(&[STREAM_TAG_INPUT]).await.unwrap();
        stream
    }

    /// 等到条件成立，最多两秒。
    async fn within_2s(what: &str, mut done: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    #[tokio::test]
    async fn crashed_session_releases_keys_and_the_next_one_connects() {
        for at_frame in [0, 40] {
            let factory = Arc::new(MockFactory::default());
            factory.emit_frames.store(true, Ordering::Relaxed);
            factory.crash_at_start.store(at_frame == 0, Ordering::Relaxed);
            factory.crash_at_frame.store(at_frame, Ordering::Relaxed);

            let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = server.local_addr();
            let host_factory = factory.clone();
            let task = tokio::spawn(async move {
                let conn = server.accept().await.unwrap().await.unwrap();
                run_host_session(conn, host_factory, HostSessionConfig::default()).await
            });
            let (_ep, conn) = connect_lan(addr).await.unwrap();
            let (mut tx, _rx) = conn.open_bi().await.unwrap();
            write_control(&mut tx, &ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                role: "client".into(),
                capabilities: Capabilities::default(),
                chain: vec![],
                allow_loop: false,
            }).await.unwrap();
            // 启动时就崩的话，这些发不出去也没关系
            let _ = write_control(&mut tx, &ControlMessage::StartStream {
                profile: VideoProfile::default(), monitor_index: -1,
            }).await;
            let mut held = None;
            if at_frame > 0 {
                let mut input = input_stream(&conn).await;
                send_input(&mut input, &[InputEvent::Key { hid: 0xE0, down: true }]).await;
                within_2s("key press", || !factory.injected.lock().unwrap().is_empty()).await;
                held = Some(input);
            }

            let crashed = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap();
            assert!(crashed.unwrap_err().is_panic(), "at_frame={at_frame}");
            if held.is_some() {
                within_2s("key release", || factory.injected.lock().unwrap().last() == Some(&(None, None))).await;
            }
            tokio::time::timeout(Duration::from_secs(2), conn.closed()).await.expect("old connection still open");

            // 同一个工厂马上能起下一个会话并出画面
            tokio::time::timeout(Duration::from_secs(2), async {
                let (mut c, next) = start(factory.clone(), HostSessionConfig::default()).await;
                start_stream(&mut c, -1).await;
                c.conn.read_datagram().await.unwrap();
                c.conn.close(0u32.into(), b"done");
                next.await.unwrap();
            })
            .await
            .expect("next session did not start");
        }
    }

    /// 固定种子的伪随机数，失败了能原样重跑。
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    #[tokio::test]
    async fn random_input_never_leaves_keys_held() {
        let factory = Arc::new(MockFactory::default());
        let injected = factory.injected.clone();
        let (mut c, task) = start(factory, HostSessionConfig::default()).await;
        start_stream(&mut c, -1).await;
        let mut input = input_stream(&c.conn).await;
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        // 主机应当做的注入和放键，None 表示放开所有键
        let mut expected: Vec<Option<InputEvent>> = Vec::new();
        for _ in 0..300 {
            match rng.below(20) {
                // 控制端失焦
                0 => {
                    send_input(&mut input, &[InputEvent::ReleaseAll]).await;
                    expected.push(None);
                }
                // 输入流断开后重开
                1 => {
                    input.finish().unwrap();
                    expected.push(None);
                    input = input_stream(&c.conn).await;
                }
                // 停流后恢复
                2 => {
                    write_control(&mut c.tx, &ControlMessage::StopStream).await.unwrap();
                    start_stream(&mut c, -1).await;
                }
                n => {
                    let down = rng.below(2) == 0;
                    let event = if n < 5 {
                        InputEvent::MouseButton { button: stream_proto::input::MouseButton::Left, down }
                    } else {
                        InputEvent::Key { hid: 0xE0 + rng.below(8) as u16, down }
                    };
                    send_input(&mut input, &[event]).await;
                    expected.push(Some(event));
                }
            }
        }
        // 会话结束时还按着一个键
        let last = InputEvent::Key { hid: 4, down: true };
        send_input(&mut input, &[last]).await;
        expected.push(Some(last));
        within_2s("all input", || injected.lock().unwrap().len() == expected.len()).await;
        c.conn.close(0u32.into(), b"done");
        task.await.unwrap();
        within_2s("final release", || injected.lock().unwrap().last() == Some(&(None, None))).await;
        let got: Vec<_> = injected.lock().unwrap().iter().map(|(e, _)| *e).collect();
        assert_eq!(&got[..expected.len()], &expected[..]);
        assert!(got[expected.len()..].iter().all(Option::is_none), "{:?}", &got[expected.len()..]);
    }

    #[tokio::test]
    async fn unplugging_the_watched_monitor_switches_to_the_primary() {
        let factory = Arc::new(MockFactory::default());
        factory.emit_frames.store(true, Ordering::Relaxed);
        // 测试不发心跳，恢复要一秒多，别让心跳超时先把流停了
        let config = HostSessionConfig { heartbeat_timeout: Duration::from_secs(30), ..Default::default() };
        let (mut c, task) = start(factory.clone(), config).await;
        start_stream(&mut c, 1).await;
        c.conn.read_datagram().await.unwrap();
        assert_eq!(factory.created.lock().unwrap().last().unwrap().1, 1);

        factory.unplugged.store(true, Ordering::Relaxed);
        factory.layout_version.fetch_add(1, Ordering::Relaxed);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let ControlMessage::HostState { monitors, active_monitor, .. } = read_control(&mut c.rx).await.unwrap()
                    && monitors.len() == 1
                {
                    assert_eq!(active_monitor, -1);
                    break;
                }
            }
        })
        .await
        .expect("controller was not told about the new monitor list");
        tokio::time::timeout(Duration::from_secs(4), async {
            while factory.created.lock().unwrap().last().unwrap().1 != -1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("capture was not moved to the primary monitor");
        let before = factory.emitted.load(Ordering::Relaxed);
        within_2s("video after unplugging", || factory.emitted.load(Ordering::Relaxed) > before + 5).await;

        let mut input = input_stream(&c.conn).await;
        send_input(&mut input, &[InputEvent::Key { hid: 4, down: true }]).await;
        within_2s("key press", || !factory.injected.lock().unwrap().is_empty()).await;
        assert_eq!(factory.injected.lock().unwrap()[0].1.unwrap().monitor_index, -1);
        c.conn.close(0u32.into(), b"done");
        task.await.unwrap();
    }

    /// 屏拔掉后、布局检查之前就重建：建不起来是因为屏没了，不能放弃编码器、也不用换采集方式。
    #[tokio::test]
    async fn rebuilding_right_after_unplugging_does_not_blame_the_encoder() {
        let enc = |id: &str| stream_proto::EncoderOption { id: id.into(), label: id.into(), codecs: vec![Codec::H264] };
        let factory = Arc::new(MockFactory { encoder_list: vec![enc("unplug:0"), enc("unplug:1")], ..Default::default() });
        factory.emit_frames.store(true, Ordering::Relaxed);
        // 测试不发心跳，恢复要一秒多，别让心跳超时先把流停了
        let config = HostSessionConfig { heartbeat_timeout: Duration::from_secs(30), ..Default::default() };
        let (mut c, task) = start(factory.clone(), config).await;
        start_stream(&mut c, 1).await;
        c.conn.read_datagram().await.unwrap();

        factory.unplugged.store(true, Ordering::Relaxed);
        // 布局还没报告变化时，换帧率会马上重建
        let profile = VideoProfile { fps: 30, ..Default::default() };
        write_control(&mut c.tx, &ControlMessage::SetProfile { profile }).await.unwrap();
        within_2s("rebuild on the missing monitor", || factory.created.lock().unwrap().len() >= 3).await;
        factory.layout_version.fetch_add(1, Ordering::Relaxed);
        within_2s("rebuild on the primary", || factory.created.lock().unwrap().last().unwrap().1 == -1).await;
        c.conn.close(0u32.into(), b"done");
        task.await.unwrap();
        let pairs = factory.created_pairs.lock().unwrap().clone();
        assert!(pairs.iter().all(|p| *p == (CaptureApi::Wgc, Some("unplug:0".into()))), "{pairs:?}");
    }

    #[tokio::test]
    async fn summary_counts_loop_stalls() {
        let factory = Arc::new(MockFactory { layout_delay: Duration::from_millis(120), ..Default::default() });
        let (c, task) = start(factory, HostSessionConfig::default()).await;
        tokio::time::sleep(LAYOUT_CHECK_INTERVAL * 2).await;
        c.conn.close(0u32.into(), b"done");
        assert!(task.await.unwrap().loop_blocked >= 1);
    }

    #[tokio::test]
    async fn controller_fin_releases_without_waiting_for_quic_timeout() {
        let (mut c, task) = start(Arc::new(MockFactory::default()), HostSessionConfig::default()).await;
        c.tx.finish().unwrap();
        tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn controller_deadline_covers_before_start_and_after_stop_and_renews() {
        for started in [false, true] {
            let cfg = HostSessionConfig {
                heartbeat_timeout: Duration::from_millis(100),
                controller_timeout: Duration::from_millis(500),
                ..Default::default()
            };
            let (mut c, task) = start(Arc::new(MockFactory::default()), cfg).await;
            if started {
                write_control(&mut c.tx, &ControlMessage::StartStream {
                    profile: VideoProfile::default(), monitor_index: -1,
                }).await.unwrap();
                write_control(&mut c.tx, &ControlMessage::StopStream).await.unwrap();
                for seq in 0..6 {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    write_control(&mut c.tx, &ControlMessage::Heartbeat { seq }).await.unwrap();
                }
                assert!(!task.is_finished());
            }
            tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
        }
    }

    /// 不发心跳也不会暂停或断开，卡住检测调快。
    fn patient(capture_api: CaptureApi) -> HostSessionConfig {
        HostSessionConfig {
            capture_api,
            heartbeat_timeout: Duration::from_secs(60),
            controller_timeout: Duration::from_secs(60),
            stall_timeout: Duration::from_millis(500),
            ..Default::default()
        }
    }

    /// 在 `within` 内是否收到视频分片
    async fn sees_video(conn: &quinn::Connection, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if let Ok(Ok(dg)) = tokio::time::timeout(Duration::from_millis(100), conn.read_datagram()).await
                && matches!(Datagram::decode(&dg), Ok(Datagram::VideoShard(_)))
            {
                return true;
            }
        }
        false
    }

    async fn drain_datagrams(conn: &quinn::Connection) {
        while let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(50), conn.read_datagram()).await {}
    }

    fn failed_gpu(changed: bool, alternate: bool) -> Arc<MockFactory> {
        let enc = |id: &str| stream_proto::EncoderOption { id: id.into(), label: id.into(), codecs: vec![Codec::H264] };
        let mut encoder_list = vec![enc("broken-open:0")];
        if alternate {
            encoder_list.push(enc("works:1"));
        }
        Arc::new(MockFactory {
            emit_frames: Arc::new(AtomicBool::new(true)),
            encoder_list,
            fail_open: Some("broken-open:0".into()),
            adapters_changed: changed,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn failed_auto_encoder_open_tries_another_encoder_before_restarting() {
        let factory = failed_gpu(false, true);
        let (mut c, task) = start(factory.clone(), HostSessionConfig {
            video_restart_at: Some(Instant::now()), ..Default::default()
        }).await;
        write_control(&mut c.tx, &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 }).await.unwrap();
        assert!(sees_video(&c.conn, Duration::from_secs(2)).await);
        c.conn.close(0u32.into(), b"done");
        assert!(!task.await.unwrap().restart_for_video);
        assert_eq!(*factory.created_encoders.lock().unwrap(), ["broken-open:0", "broken-open:0", "works:1"]);
    }

    #[tokio::test]
    async fn stale_adapter_close_reason_matches_supervision() {
        let now = Instant::now();
        for video_restart_at in [None, Some(now + Duration::from_secs(120)), Some(now)] {
            let supervised = video_restart_at == Some(now);
            let factory = failed_gpu(true, false);
            let (mut c, task) = start(factory.clone(), HostSessionConfig {
                video_restart_at, ..Default::default()
            }).await;
            write_control(&mut c.tx, &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 }).await.unwrap();
            let err = tokio::time::timeout(Duration::from_secs(3), c.conn.closed()).await.unwrap();
            let quinn::ConnectionError::ApplicationClosed(close) = err else { panic!("{err:?}") };
            let expected = if supervised { stream_proto::VideoFailure::Restarting } else { stream_proto::VideoFailure::Unavailable };
            assert_eq!(&close.reason[..], expected.reason());
            let summary = task.await.unwrap();
            assert_eq!(summary.restart_for_video, supervised);
            assert_eq!(summary.frames_sent, 0);
            assert_eq!(factory.created.lock().unwrap().len(), 1, "can't reuse the old adapter");
        }
    }

    #[tokio::test]
    async fn stuck_driver_does_not_start_a_second_pipeline_or_prevent_agent_replacement() {
        let (release, blocked) = std::sync::mpsc::channel();
        let factory = Arc::new(MockFactory { blocked_open: Some(Mutex::new(blocked)), ..Default::default() });
        let (mut c, task) = start(factory.clone(), HostSessionConfig {
            video_restart_at: Some(Instant::now()), ..Default::default()
        }).await;
        write_control(&mut c.tx, &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 }).await.unwrap();
        let mut seq = 0;
        let err = tokio::time::timeout(Duration::from_secs(13), async {
            loop {
                tokio::select! {
                    err = c.conn.closed() => break err,
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {
                        seq += 1;
                        let _ = write_control(&mut c.tx, &ControlMessage::Heartbeat { seq }).await;
                    }
                }
            }
        }).await.unwrap();
        assert!(matches!(err, quinn::ConnectionError::ApplicationClosed(ref close)
            if &close.reason[..] == stream_proto::VideoFailure::Restarting.reason()));
        assert!(tokio::time::timeout(Duration::from_secs(1), task).await.unwrap().unwrap().restart_for_video);
        assert_eq!(factory.created.lock().unwrap().len(), 1);
        release.send(()).unwrap();
    }

    #[tokio::test]
    async fn persistent_open_failure_reports_progress_and_stops_retrying() {
        let factory = failed_gpu(false, false);
        let (mut c, task) = start(factory.clone(), HostSessionConfig {
            video_restart_at: Some(Instant::now()), ..Default::default()
        }).await;
        write_control(&mut c.tx, &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 }).await.unwrap();
        let (conn, mut tx, mut rx) = (c.conn.clone(), c.tx, c.rx);
        let beats = tokio::spawn(async move {
            for seq in 1..=90 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if write_control(&mut tx, &ControlMessage::Heartbeat { seq }).await.is_err() { break; }
            }
        });
        let msg = tokio::time::timeout(Duration::from_secs(3), read_control(&mut rx)).await.unwrap().unwrap();
        assert!(matches!(msg, ControlMessage::HeartbeatAck { video_recovering: true, .. }));
        let err = tokio::time::timeout(Duration::from_secs(8), conn.closed()).await.unwrap();
        assert!(matches!(err, quinn::ConnectionError::ApplicationClosed(ref close)
            if &close.reason[..] == stream_proto::VideoFailure::Restarting.reason()));
        assert!(task.await.unwrap().restart_for_video);
        assert!(factory.created.lock().unwrap().len() <= 6);
        beats.abort();
    }

    #[tokio::test]
    async fn dead_encoder_falls_back_and_is_skipped_next_session() {
        let enc = |id: &str| stream_proto::EncoderOption { id: id.into(), label: id.into(), codecs: vec![Codec::H264] };
        // id 只在这个测试里用，进程里放弃过的编码器名单是全局的
        let factory = Arc::new(MockFactory {
            emit_frames: Arc::new(AtomicBool::new(true)),
            encoder_list: vec![enc("deadtest:0"), enc("oktest:0")],
            dead_encoder: Some("deadtest:0".into()),
            ..Default::default()
        });
        let created = factory.created_encoders.clone();

        for round in 0..2 {
            let (mut c, host_task) = start(factory.clone(), HostSessionConfig::default()).await;
            write_control(
                &mut c.tx,
                &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 },
            )
            .await
            .unwrap();
            // 三次失败分别等 0.5、1 秒，换编码器后立刻重建：3 秒内应该出画面
            assert!(sees_video(&c.conn, Duration::from_secs(3)).await, "round {round}: no video after fallback");
            c.conn.close(0u32.into(), b"done");
            let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
        }
        let created = created.lock().unwrap().clone();
        let dead = |list: &[String]| list.iter().filter(|e| *e == "deadtest:0").count();
        let first_ok = created.iter().position(|e| e == "oktest:0").expect("never switched");
        assert_eq!(dead(&created[..first_ok]), 3, "first session tries the dead encoder 3 times: {created:?}");
        // 第二次连接：自动选到它时直接换，最多再建一次
        assert!(dead(&created[first_ok..]) == 0, "second session skips the dead encoder: {created:?}");
    }

    /// 采集环节出错（锁屏、切桌面之类）和编码器无关：退避重试，不能把编码器停掉。
    #[tokio::test]
    async fn capture_errors_do_not_disable_the_encoder() {
        for (kind, name) in [(CaptureFault::Open, "open"), (CaptureFault::Runtime, "run"), (CaptureFault::Stall, "stall")] {
            let enc = |id: &str| stream_proto::EncoderOption { id: id.into(), label: id.into(), codecs: vec![Codec::H264] };
            let good = format!("capfault-{name}:0");
            let factory = Arc::new(MockFactory {
                emit_frames: Arc::new(AtomicBool::new(true)),
                encoder_list: vec![enc(&good), enc(&format!("capfault-{name}:1"))],
                capture_faults: Mutex::new([kind; 3].into()),
                ..Default::default()
            });
            let (mut c, host_task) = start(factory.clone(), patient(CaptureApi::Dxgi)).await;
            write_control(&mut c.tx, &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 })
                .await
                .unwrap();
            assert!(sees_video(&c.conn, Duration::from_secs(8)).await, "{name}: no video");
            c.conn.close(0u32.into(), b"done");
            let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
            let created = factory.created_pairs.lock().unwrap().clone();
            assert!(created.iter().all(|(_, id)| id.as_ref() == Some(&good)), "{name}: switched encoder: {created:?}");
            assert!(!GIVEN_UP_ENCODERS.lock().unwrap().iter().any(|e| format!("{e:?}").contains(&good)), "{name}");
        }
    }

    /// 画面进了编码器却一直不出帧，仍然是编码器的问题。
    #[tokio::test]
    async fn encoder_that_swallows_frames_is_still_replaced() {
        let enc = |id: &str| stream_proto::EncoderOption { id: id.into(), label: id.into(), codecs: vec![Codec::H264] };
        let factory = Arc::new(MockFactory {
            emit_frames: Arc::new(AtomicBool::new(true)),
            encoder_list: vec![enc("silent:0"), enc("silent:1")],
            silent_encoder: Some("silent:0".into()),
            ..Default::default()
        });
        let cfg = HostSessionConfig { stall_timeout: Duration::from_millis(200), ..patient(CaptureApi::Dxgi) };
        let (mut c, host_task) = start(factory.clone(), cfg).await;
        write_control(&mut c.tx, &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 })
            .await
            .unwrap();
        assert!(sees_video(&c.conn, Duration::from_secs(8)).await);
        c.conn.close(0u32.into(), b"done");
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
        assert_eq!(factory.created_encoders.lock().unwrap().last().unwrap(), "silent:1");
    }

    /// 两个编码器和各自排好的故障。
    fn faulty_encoders(prefix: &str, faults: [(usize, Codec, Vec<EncoderFault>); 2]) -> Arc<MockFactory> {
        let ids = [format!("{prefix}:0"), format!("{prefix}:1")];
        let enc = |id: &String| stream_proto::EncoderOption { id: id.clone(), label: id.clone(), codecs: vec![Codec::H264, Codec::Hevc] };
        Arc::new(MockFactory {
            codecs: vec![Codec::H264, Codec::Hevc],
            emit_frames: Arc::new(AtomicBool::new(true)),
            encoder_list: ids.iter().map(enc).collect(),
            encoder_faults: Mutex::new(
                faults.into_iter().map(|(i, codec, list)| ((ids[i].clone(), codec), list.into())).collect(),
            ),
            ..Default::default()
        })
    }

    fn created_ids(factory: &MockFactory) -> Vec<String> {
        factory.created_at.lock().unwrap().iter().map(|c| c.0.clone()).collect()
    }

    async fn wait_created(factory: &MockFactory, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while factory.created_at.lock().unwrap().len() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("管线没按时建出来");
    }

    #[tokio::test]
    async fn manually_chosen_encoder_starts_with_a_clean_failure_count() {
        use EncoderFault::Error;
        let factory = faulty_encoders("manual", [(0, Codec::H264, vec![Error; 9]), (1, Codec::H264, vec![Error])]);
        let (mut c, host_task) = start(factory.clone(), patient(CaptureApi::Dxgi)).await;
        write_control(&mut c.tx, &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 })
            .await
            .unwrap();
        // 第一个编码器失败两次，下一次重试之前手动换掉
        wait_created(&factory, 2).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        write_control(&mut c.tx, &ControlMessage::SetEncoder { id: Some("manual:1".into()) }).await.unwrap();
        // 新编码器失败一次：按第一次算，500 ms 后还用它
        assert!(sees_video(&c.conn, Duration::from_millis(1300)).await, "{:?}", created_ids(&factory));
        c.conn.close(0u32.into(), b"done");
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
        assert_eq!(created_ids(&factory)[2..], ["manual:1", "manual:1"]);
    }

    /// 换格式、换屏、插拔显示器、停流后重新开始，之前攒的失败次数都不算数。
    #[tokio::test]
    async fn a_new_codec_monitor_or_stream_starts_with_a_clean_failure_count() {
        use EncoderFault::Error;
        let caps = Capabilities { codecs: vec![Codec::H264, Codec::Hevc], ..Default::default() };
        let hevc = VideoProfile { codec: Codec::Hevc, ..Default::default() };
        let start_msg = ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: 0 };
        for (name, codec, msgs) in [
            ("codec", Codec::Hevc, vec![ControlMessage::SetProfile { profile: hevc }]),
            ("monitor", Codec::H264, vec![ControlMessage::SetMonitor { monitor_index: 1 }]),
            ("stop", Codec::H264, vec![ControlMessage::StopStream, start_msg.clone()]),
            ("layout", Codec::H264, vec![]),
        ] {
            // 换之前失败两次，换之后再失败一次：加起来到了三次，但不能因此放弃编码器
            let before = if codec == Codec::H264 { 3 } else { 2 };
            let factory = faulty_encoders(
                &format!("clean-{name}"),
                [(0, Codec::H264, vec![Error; before]), (0, Codec::Hevc, vec![Error])],
            );
            let cfg = HostSessionConfig { layout_settle_delay: Duration::from_millis(50), ..patient(CaptureApi::Dxgi) };
            let (mut c, host_task, _) = start_with(factory.clone(), cfg, caps.clone()).await;
            write_control(&mut c.tx, &start_msg).await.unwrap();
            wait_created(&factory, 2).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            for msg in &msgs {
                write_control(&mut c.tx, msg).await.unwrap();
            }
            if name == "layout" {
                factory.layout_version.fetch_add(1, Ordering::Relaxed);
            }
            assert!(sees_video(&c.conn, Duration::from_millis(1300)).await, "{name}: {:?}", created_ids(&factory));
            c.conn.close(0u32.into(), b"done");
            let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
            assert_eq!(created_ids(&factory), vec![format!("clean-{name}:0"); 4], "{name}");
        }
    }

    #[tokio::test]
    async fn giving_up_on_hevc_keeps_the_encoder_for_h264() {
        let factory = faulty_encoders("percodec", [(0, Codec::Hevc, vec![EncoderFault::Error; 3]), (1, Codec::H264, vec![])]);
        let caps = Capabilities { codecs: vec![Codec::H264, Codec::Hevc], ..Default::default() };
        for (codec, expected) in [(Codec::Hevc, "percodec:1"), (Codec::H264, "percodec:0")] {
            let (mut c, host_task, _) = start_with(factory.clone(), patient(CaptureApi::Dxgi), caps.clone()).await;
            let profile = VideoProfile { codec, ..Default::default() };
            write_control(&mut c.tx, &ControlMessage::StartStream { profile, monitor_index: -1 }).await.unwrap();
            assert!(sees_video(&c.conn, Duration::from_secs(5)).await);
            c.conn.close(0u32.into(), b"done");
            let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
            assert_eq!(created_ids(&factory).last().unwrap(), expected, "{codec}: {:?}", created_ids(&factory));
        }
    }

    #[tokio::test]
    async fn switching_encoder_after_end_of_stream_restarts_the_backoff() {
        use EncoderFault::{Eos, Error};
        let factory = faulty_encoders("eosswitch", [(0, Codec::H264, vec![Error, Error, Eos]), (1, Codec::H264, vec![Error])]);
        let (mut c, host_task) = start(factory.clone(), patient(CaptureApi::Dxgi)).await;
        write_control(&mut c.tx, &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 })
            .await
            .unwrap();
        wait_created(&factory, 5).await;
        c.conn.close(0u32.into(), b"done");
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
        let created = factory.created_at.lock().unwrap().clone();
        assert_eq!((created[3].0.as_str(), created[4].0.as_str()), ("eosswitch:1", "eosswitch:1"));
        let wait = created[4].1 - created[3].1;
        assert!(wait < Duration::from_millis(1200), "换上的编码器沿用了旧的退避：{wait:?}");
    }

    /// 2026-12-11 GUOSHUCHENG：NVENC 一帧不出，换到 Quick Sync 后 WGC 采集又起不来。
    /// 以前退回自动选 → 又选到 NVENC → 又换回 Quick Sync，每秒来回几次停不下来，一直黑屏。
    /// 现在应该换 DXGI 采集（编码器不变）出画面，而且不会来回切换。
    #[tokio::test]
    async fn capture_failure_on_fallback_encoder_tries_dxgi_without_ping_pong() {
        let enc = |id: &str| stream_proto::EncoderOption { id: id.into(), label: id.into(), codecs: vec![Codec::H264] };
        let factory = Arc::new(MockFactory {
            emit_frames: Arc::new(AtomicBool::new(true)),
            encoder_list: vec![enc("pingdead:0"), enc("pingqsv:0")],
            dead_encoder: Some("pingdead:0".into()),
            wgc_fails_with_encoder: Some("pingqsv:0".into()),
            ..Default::default()
        });
        let pairs = factory.created_pairs.clone();
        let (mut c, host_task) = start(factory.clone(), HostSessionConfig::default()).await;
        write_control(&mut c.tx, &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 })
            .await
            .unwrap();
        assert!(sees_video(&c.conn, Duration::from_secs(4)).await, "no video: {:?}", pairs.lock().unwrap());
        c.conn.close(0u32.into(), b"done");
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
        let pairs = pairs.lock().unwrap().clone();
        assert!(
            pairs.contains(&(CaptureApi::Dxgi, Some("pingqsv:0".into()))),
            "should retry the fallback encoder with DXGI: {pairs:?}"
        );
        // 3 次 NVENC + 1 次 WGC/Quick Sync + DXGI/Quick Sync，再多就是在来回切
        assert!(pairs.len() <= 6, "encoders ping-ponged: {pairs:?}");
    }

    /// 2026-12-11 GUOSHUCHENG（系统服务）：主屏 WGC 出过画面后切到核显那块屏，WGC 起不来；
    /// 以前出过画面就不再换 DXGI，一直重试、画面停在上一块屏。现在切屏后应该换 DXGI 出画面
    #[tokio::test]
    async fn switching_to_monitor_where_wgc_fails_falls_back_to_dxgi() {
        let factory = Arc::new(MockFactory {
            emit_frames: Arc::new(AtomicBool::new(true)),
            wgc_fails_on_monitor: Some(1),
            ..Default::default()
        });
        let created = factory.created.clone();
        let (mut c, host_task) = start(factory.clone(), HostSessionConfig::default()).await;
        write_control(&mut c.tx, &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: 0 })
            .await
            .unwrap();
        assert!(sees_video(&c.conn, Duration::from_secs(2)).await);
        write_control(&mut c.tx, &ControlMessage::SetMonitor { monitor_index: 1 }).await.unwrap();
        write_control(&mut c.tx, &ControlMessage::Heartbeat { seq: 1 }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let list = created.lock().unwrap().clone();
        assert!(
            list.iter().any(|(api, monitor, _)| *api == CaptureApi::Dxgi && *monitor == 1),
            "should fall back to DXGI on monitor 1: {list:?}"
        );
        // 切回主屏时重新用 WGC
        write_control(&mut c.tx, &ControlMessage::SetMonitor { monitor_index: 0 }).await.unwrap();
        write_control(&mut c.tx, &ControlMessage::Heartbeat { seq: 2 }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let last = *created.lock().unwrap().last().unwrap();
        assert_eq!((last.0, last.1), (CaptureApi::Wgc, 0));
        c.conn.close(0u32.into(), b"done");
        let _ = tokio::time::timeout(Duration::from_secs(2), host_task).await;
    }

    #[tokio::test]
    async fn capture_denied_revoked_or_stalled_ends_without_reopening() {
        for case in ["denied", "revoked", "stalled"] {
            let factory = Arc::new(MockFactory {
                stop_on_failure: true,
                fail_wgc: case == "denied",
                dead_encoder: (case == "revoked").then(|| "native".into()),
                encoder_list: vec![stream_proto::EncoderOption {
                    id: "native".into(), label: "test".into(), codecs: vec![Codec::H264],
                }],
                ..Default::default()
            });
            let cfg = HostSessionConfig { stall_timeout: Duration::from_millis(300), ..Default::default() };
            let (mut c, host) = start(factory.clone(), cfg).await;
            write_control(&mut c.tx,
                &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 }
            ).await.unwrap();
            let summary = tokio::time::timeout(Duration::from_secs(3), host).await.unwrap().unwrap();
            assert_eq!(factory.created.lock().unwrap().len(), 1, "{case}");
            assert_eq!(summary.rebuild_count, 0, "{case}");
            assert!(!summary.fell_back_to_dxgi);
            let close = tokio::time::timeout(Duration::from_secs(2), c.conn.closed()).await.unwrap();
            assert!(matches!(&close, quinn::ConnectionError::ApplicationClosed(c)
                     if stream_proto::host_ended_on_purpose(&c.reason)), "{case}: {close:?}");
        }
    }

    #[tokio::test]
    async fn wgc_fallback_clock_ping_and_heartbeat_pause_resume() {
        let factory = Arc::new(MockFactory {
            fail_wgc: true,
            layout_version: Arc::new(AtomicUsize::new(1)),
            emit_frames: Arc::new(AtomicBool::new(true)),
            ..Default::default()
        });
        let created = factory.created.clone();
        let host_cfg = HostSessionConfig {
            heartbeat_timeout: Duration::from_millis(350),
            layout_settle_delay: Duration::from_millis(50),
            ..Default::default()
        };
        let (mut c, host_task) = start(factory, host_cfg).await;

        write_control(
            &mut c.tx,
            &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 },
        )
        .await
        .unwrap();

        // ClockPing -> ClockPong，同时应收到视频
        c.conn.send_datagram(ClockPing { seq: 1, client_tx_us: 123 }.encode()).unwrap();
        let mut got_pong = false;
        let mut got_video = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && (!got_pong || !got_video) {
            if let Ok(Ok(dg)) = tokio::time::timeout(Duration::from_millis(200), c.conn.read_datagram()).await {
                match Datagram::decode(&dg) {
                    Ok(Datagram::ClockPong(p)) if p.seq == 1 => got_pong = true,
                    Ok(Datagram::VideoShard(_)) => got_video = true,
                    _ => {}
                }
            }
        }
        assert!(got_pong);
        assert!(got_video);

        // 停发心跳：超时后主机暂停推流
        tokio::time::sleep(Duration::from_millis(600)).await;
        drain_datagrams(&c.conn).await;
        assert!(!sees_video(&c.conn, Duration::from_millis(300)).await, "host should pause without heartbeats");

        // 心跳恢复：主机自动恢复推流（控制端不需要再发 StartStream）
        let hb_task = {
            let mut tx = c.tx;
            tokio::spawn(async move {
                for seq in 1..=20u64 {
                    if write_control(&mut tx, &ControlMessage::Heartbeat { seq }).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                tx
            })
        };
        assert!(sees_video(&c.conn, Duration::from_secs(1)).await, "host should resume after heartbeats return");
        let _tx = hb_task.await.unwrap();

        c.conn.close(0u32.into(), b"bye");
        let summary = host_task.await.unwrap();
        assert!(summary.fell_back_to_dxgi);
        assert!(summary.frames_sent > 0);
        assert!(summary.heartbeat_pauses >= 1);
        let apis: Vec<CaptureApi> = created.lock().unwrap().iter().map(|c| c.0).collect();
        assert_eq!(apis[0], CaptureApi::Wgc);
        assert_eq!(apis[1], CaptureApi::Dxgi);
        drop(c.rx);
    }

    #[tokio::test]
    async fn monitor_validation_profile_switch_and_keyframe_requests() {
        let factory = Arc::new(MockFactory {
            layout_version: Arc::new(AtomicUsize::new(1)),
            emit_frames: Arc::new(AtomicBool::new(true)),
            ..Default::default()
        });
        let created = factory.created.clone();
        let keyframes = factory.keyframes.clone();
        let layout = factory.layout_version.clone();
        let (mut c, host_task) = start(factory, HostSessionConfig {
            capture_api: CaptureApi::Dxgi,
            layout_settle_delay: Duration::from_millis(50),
            ..Default::default()
        })
        .await;

        // 不存在的显示器序号回退到主屏（-1），不会触发错误的 WGC→DXGI 降级
        write_control(
            &mut c.tx,
            &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: 7 },
        )
        .await
        .unwrap();
        assert!(sees_video(&c.conn, Duration::from_secs(1)).await);
        assert_eq!(created.lock().unwrap()[0].1, -1);

        // 关键帧请求：冷却期外立即执行，冷却期内合并
        let before = keyframes.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(150)).await;
        write_control(&mut c.tx, &ControlMessage::RequestKeyframe).await.unwrap();
        write_control(&mut c.tx, &ControlMessage::RequestKeyframe).await.unwrap();
        write_control(&mut c.tx, &ControlMessage::Heartbeat { seq: 1 }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(keyframes.load(Ordering::Relaxed), before + 1, "first request is immediate, second coalesced");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(keyframes.load(Ordering::Relaxed), before + 2, "coalesced request runs after cooldown");

        // 只改分辨率：在线切换；改帧率：重建管线
        let p720 = VideoProfile { height: 720, ..VideoProfile::default() };
        write_control(&mut c.tx, &ControlMessage::SetProfile { profile: p720 }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(created.lock().unwrap().len(), 1);
        let p720_30 = VideoProfile { fps: 30, ..p720 };
        write_control(&mut c.tx, &ControlMessage::SetProfile { profile: p720_30 }).await.unwrap();
        write_control(&mut c.tx, &ControlMessage::Heartbeat { seq: 2 }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        {
            let list = created.lock().unwrap();
            assert_eq!(list.len(), 2);
            assert_eq!(list[1].2, p720_30);
        }

        // 切到第二块屏，再模拟显示器布局变化：主机推送新的 HostState 并重建
        write_control(&mut c.tx, &ControlMessage::SetMonitor { monitor_index: 1 }).await.unwrap();
        write_control(&mut c.tx, &ControlMessage::Heartbeat { seq: 3 }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(created.lock().unwrap().last().unwrap().1, 1);
        layout.fetch_add(1, Ordering::Relaxed);
        let msg = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match read_control(&mut c.rx).await.unwrap() {
                    ControlMessage::HostState { monitors, .. } => break monitors,
                    _ => continue,
                }
            }
        })
        .await
        .expect("host should push HostState after layout change");
        assert_eq!(msg.len(), 2);

        write_control(&mut c.tx, &ControlMessage::StopStream).await.unwrap();
        c.conn.close(0u32.into(), b"bye");
        let summary = host_task.await.unwrap();
        assert!(summary.rebuild_count >= 3);
    }

    #[tokio::test]
    async fn cbr_padding_uses_no_frame_number_shards_fec_or_retransmit_bandwidth() {
        let picture = b"\0\0\0\x01\x65\x88\x80";
        let filler = [&b"\0\0\x01\x0c"[..], &[0xff; 4096], &[0x80]].concat();
        let frame = |data| EncodedFrame {
            data: Bytes::from(data), is_keyframe: true, capture_us: 0, encode_us: 0,
        };
        let factory = Arc::new(MockFactory {
            initial_frames: vec![frame(filler.clone()), frame([&picture[..], &filler].concat())],
            ..Default::default()
        });
        let (mut c, task) = start(factory, HostSessionConfig::default()).await;
        write_control(&mut c.tx, &ControlMessage::StartStream {
            profile: VideoProfile::default(), monitor_index: -1,
        }).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            let (mut got_shard, mut got_fec, mut got_retry) = (false, false, false);
            while !(got_shard && got_fec && got_retry) {
                match Datagram::decode_bytes(c.conn.read_datagram().await.unwrap()).unwrap() {
                    Datagram::VideoShard(s) => {
                        assert_eq!((s.frame_id, s.shard_count, s.seq), (1, 1, 1));
                        assert_eq!(&s.payload[..], picture);
                        if s.is_retransmit {
                            got_retry = true;
                        } else {
                            got_shard = true;
                            let nack = stream_proto::datagram::VideoNack { frame_id: 1, missing_shards: vec![0] };
                            c.conn.send_datagram(nack.encode()).unwrap();
                        }
                    }
                    Datagram::VideoFec(f) => {
                        assert_eq!((f.frame_id, f.shard_count, f.seq), (1, 1, 2));
                        assert_eq!(&f.payload[..], picture);
                        got_fec = true;
                    }
                    _ => {}
                }
            }
        }).await.unwrap();
        c.conn.close(0u32.into(), b"bye");
        assert_eq!(task.await.unwrap().frames_sent, 1);
    }

    /// 开一路一直出帧的流，返回客户端和主机任务。
    async fn start_streaming(whole_frame_fec: bool) -> (TestClient, JoinHandle<HostSessionSummary>) {
        let factory = Arc::new(MockFactory { emit_frames: Arc::new(AtomicBool::new(true)), ..Default::default() });
        let caps = Capabilities { whole_frame_fec, ..Default::default() };
        // 用到的测试不持续发心跳，机器慢时收满要看的帧会超过默认的 2 秒
        let config = HostSessionConfig { heartbeat_timeout: Duration::from_secs(30), ..Default::default() };
        let (mut c, task, _) = start_with(factory, config, caps).await;
        write_control(&mut c.tx, &ControlMessage::StartStream {
            profile: VideoProfile::default(), monitor_index: -1,
        }).await.unwrap();
        (c, task)
    }

    /// 发几个丢包 2% 的接收报告，等主机处理完。
    async fn report_loss(c: &mut TestClient) {
        for _ in 0..3 {
            write_control(&mut c.tx, &ControlMessage::ReceiverReport { received: 980, lost: 20, rx_kbps: 15_000 })
                .await
                .unwrap();
        }
        write_control(&mut c.tx, &ControlMessage::Heartbeat { seq: 1 }).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(read_control(&mut c.rx).await.unwrap(), ControlMessage::HeartbeatAck { .. }) {}
        })
        .await
        .unwrap();
    }

    /// 下一个视频包或冗余包：(帧号, 是否关键帧, 整帧冗余标志, 分组大小, 是否冗余包)。
    async fn next_video_packet(conn: &quinn::Connection) -> (u32, bool, bool, u8, bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match Datagram::decode_bytes(conn.read_datagram().await.unwrap()).unwrap() {
                    Datagram::VideoShard(s) => {
                        return (s.frame_id, s.is_keyframe, s.whole_frame_fec, s.fec_group_size, false);
                    }
                    Datagram::VideoFec(f) => {
                        return (f.frame_id, f.is_keyframe, f.whole_frame_fec, f.fec_group_size, true);
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("2 秒内没有收到视频")
    }

    #[tokio::test]
    async fn old_controller_keeps_xor_fec_at_the_standard_size_despite_loss() {
        let (mut c, task) = start_streaming(false).await;
        report_loss(&mut c).await;
        let (mut last, mut keys, mut inters, mut fecs) = (0, 0, 0, 0);
        // 关键帧每 30 帧一个，看 90 帧足够两种都碰到报告之后的
        let mut first = None;
        while last < *first.get_or_insert(last) + 90 {
            let (frame_id, keyframe, whole, group_size, fec) = next_video_packet(&c.conn).await;
            assert!(!whole, "{frame_id}");
            assert_eq!(group_size, if keyframe { 8 } else { 16 }, "{frame_id}");
            last = frame_id;
            keys += u32::from(keyframe);
            inters += u32::from(!keyframe);
            fecs += u32::from(fec);
        }
        assert!(keys > 0 && inters > 0 && fecs > 0);
        c.conn.close(0u32.into(), b"bye");
        task.await.unwrap();
    }

    #[tokio::test]
    async fn whole_frame_fec_controller_gets_more_redundancy_after_loss() {
        let (mut c, task) = start_streaming(true).await;
        // 报告之前是默认冗余量
        for _ in 0..8 {
            let (frame_id, keyframe, whole, group_size, _) = next_video_packet(&c.conn).await;
            assert!(whole, "{frame_id}");
            assert_eq!(group_size, if keyframe { 8 } else { 16 }, "{frame_id}");
        }
        report_loss(&mut c).await;
        let (mut new_shard, mut new_fec, mut new_keyframe) = (false, false, false);
        let mut reported = false;
        tokio::time::timeout(Duration::from_secs(4), async {
            while !(new_shard && new_fec && new_keyframe) {
                let (frame_id, keyframe, whole, group_size, fec) = next_video_packet(&c.conn).await;
                assert!(whole, "{frame_id}");
                if keyframe {
                    assert_eq!(group_size, 8, "{frame_id}");
                    new_keyframe |= reported;
                } else if group_size == 3 {
                    reported = true;
                    new_shard |= !fec;
                    new_fec |= fec;
                } else {
                    // 报告处理前排着队的旧帧
                    assert!(group_size == 16 && !reported, "{frame_id} {group_size}");
                }
            }
        })
        .await
        .expect("丢包后分组没有变小");
        c.conn.close(0u32.into(), b"bye");
        task.await.unwrap();
    }

    /// 丢得很重、码率控制器测出线路容量以后，冗余退回默认量。
    #[tokio::test]
    async fn measured_capacity_keeps_the_standard_fec_despite_loss() {
        let (mut c, task) = start_streaming(true).await;
        for _ in 0..3 {
            write_control(&mut c.tx, &ControlMessage::ReceiverReport { received: 600, lost: 400, rx_kbps: 10_000 })
                .await
                .unwrap();
        }
        write_control(&mut c.tx, &ControlMessage::Heartbeat { seq: 1 }).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(read_control(&mut c.rx).await.unwrap(), ControlMessage::HeartbeatAck { .. }) {}
        })
        .await
        .unwrap();
        let (mut first, mut last) = (None, 0);
        while last < *first.get_or_insert(last) + 90 {
            let (frame_id, keyframe, _, group_size, _) = next_video_packet(&c.conn).await;
            assert_eq!(group_size, if keyframe { 8 } else { 16 }, "{frame_id}");
            last = frame_id;
        }
        c.conn.close(0u32.into(), b"bye");
        task.await.unwrap();
    }

    #[tokio::test]
    async fn codec_is_limited_to_what_both_sides_support() {
        async fn video_codec(conn: &quinn::Connection) -> Codec {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Ok(Ok(dg)) = tokio::time::timeout(Duration::from_millis(100), conn.read_datagram()).await
                    && let Ok(Datagram::VideoShard(shard)) = Datagram::decode(&dg)
                {
                    return shard.codec;
                }
            }
            panic!("2 秒内没有收到视频");
        }
        let both = || Capabilities { codecs: vec![Codec::H264, Codec::Hevc], ..Default::default() };
        let hevc = VideoProfile { codec: Codec::Hevc, ..Default::default() };
        let host_cfg = || HostSessionConfig { layout_settle_delay: Duration::from_millis(50), ..Default::default() };
        let new_factory = |codecs: Vec<Codec>| {
            Arc::new(MockFactory {
                codecs,
                layout_version: Arc::new(AtomicUsize::new(1)),
                emit_frames: Arc::new(AtomicBool::new(true)),
                ..Default::default()
            })
        };

        // 双方都支持 HEVC：主机报告能力，按要求用 HEVC 编码
        let factory = new_factory(vec![Codec::H264, Codec::Hevc]);
        let created = factory.created.clone();
        let (mut c, host_task, host_caps) = start_with(factory, host_cfg(), both()).await;
        assert_eq!(host_caps.codecs, vec![Codec::H264, Codec::Hevc]);
        write_control(&mut c.tx, &ControlMessage::StartStream { profile: hevc, monitor_index: -1 })
            .await
            .unwrap();
        assert_eq!(video_codec(&c.conn).await, Codec::Hevc);
        assert_eq!(created.lock().unwrap().last().unwrap().2.codec, Codec::Hevc);

        // 运行中要求主机不支持的 AV1：退回 H.264，并重建管线
        let av1 = VideoProfile { codec: Codec::Av1, ..Default::default() };
        write_control(&mut c.tx, &ControlMessage::SetProfile { profile: av1 }).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while video_codec(&c.conn).await != Codec::H264 {
            assert!(Instant::now() < deadline, "主机一直没有换成 H.264");
        }
        assert_eq!(created.lock().unwrap().last().unwrap().2.codec, Codec::H264);
        c.conn.close(0u32.into(), b"done");
        host_task.await.unwrap();

        // 控制端只能解 H.264：即使要求 HEVC，主机也只发 H.264
        let factory = new_factory(vec![Codec::H264, Codec::Hevc]);
        let (mut c, host_task, _) = start_with(factory, host_cfg(), Capabilities::default()).await;
        write_control(&mut c.tx, &ControlMessage::StartStream { profile: hevc, monitor_index: -1 })
            .await
            .unwrap();
        assert_eq!(video_codec(&c.conn).await, Codec::H264);
        c.conn.close(0u32.into(), b"done");
        host_task.await.unwrap();

        // 主机只能编 H.264
        let (mut c, host_task, host_caps) = start_with(new_factory(Vec::new()), host_cfg(), both()).await;
        assert_eq!(host_caps.codecs, vec![Codec::H264]);
        write_control(&mut c.tx, &ControlMessage::StartStream { profile: hevc, monitor_index: -1 })
            .await
            .unwrap();
        assert_eq!(video_codec(&c.conn).await, Codec::H264);
        c.conn.close(0u32.into(), b"done");
        host_task.await.unwrap();
    }

    #[tokio::test]
    async fn input_stream_is_injected_in_order_and_released_on_exit() {
        use stream_proto::MouseButton;

        let factory = Arc::new(MockFactory::default());
        factory.emit_frames.store(true, Ordering::Relaxed);
        let injected = factory.injected.clone();
        let (mut c, host) = start(factory, HostSessionConfig::default()).await;

        let p720 = VideoProfile { height: 720, ..VideoProfile::default() };
        write_control(
            &mut c.tx,
            &ControlMessage::StartStream { profile: p720, monitor_index: 1 },
        )
        .await
        .unwrap();
        assert!(sees_video(&c.conn, Duration::from_secs(3)).await);

        let events = [
            InputEvent::MouseMove { x: 100, y: 200 },
            InputEvent::MouseButton { button: MouseButton::Left, down: true },
            InputEvent::Key { hid: 0xE3, down: true },
            InputEvent::ReleaseAll,
            InputEvent::Wheel { dx: 0, dy: -120 },
        ];
        let mut input = c.conn.open_uni().await.unwrap();
        input.write_all(&[STREAM_TAG_INPUT]).await.unwrap();
        for ev in events {
            input.write_all(&ev.encode()).await.unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        while injected.lock().unwrap().len() < events.len() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let target = InputTarget { monitor_index: 1, video_width: 1280, video_height: 720 };
        assert_eq!(
            *injected.lock().unwrap(),
            vec![
                (Some(events[0]), Some(target)),
                (Some(events[1]), Some(target)),
                (Some(events[2]), Some(target)),
                (None, None),
                (Some(events[4]), Some(target)),
            ]
        );

        // 会话结束（控制端断开）后必须再抬起一次所有按键
        c.conn.close(0u32.into(), b"bye");
        let summary = host.await.unwrap();
        assert_eq!(summary.input_events, events.len() as u64);
        let deadline = Instant::now() + Duration::from_secs(3);
        while injected.lock().unwrap().len() <= events.len() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(injected.lock().unwrap().last(), Some(&(None, None)));
        assert!(injected.lock().unwrap().len() > events.len());
    }

    #[tokio::test]
    async fn negotiated_cursor_toggles_keep_dxgi_running_and_report_stationary_position() {
        async fn next(rx: &mut quinn::RecvStream) -> ControlMessage {
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let msg = read_control(rx).await.unwrap();
                    if !matches!(msg, ControlMessage::HostStats { .. }) {
                        return msg;
                    }
                }
            }).await.expect("光标消息或心跳回复超时")
        }

        let factory = Arc::new(MockFactory::default());
        factory.emit_frames.store(true, Ordering::Relaxed);
        let caps = Capabilities { cursor_position: true, ..Default::default() };
        let config = HostSessionConfig { capture_api: CaptureApi::Dxgi, ..Default::default() };
        let (mut c, task, host_caps) = start_with(factory.clone(), config, caps).await;
        assert!(host_caps.cursor_position);
        let control = |enabled| ControlMessage::SetControl { enabled };
        let position = |monitor_index, position| ControlMessage::CursorPosition { monitor_index, position };
        let start = ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 };
        // 直接以仅观看进入，也必须从第一帧就禁用采集器的光标合成。
        write_control(&mut c.tx, &control(false)).await.unwrap();
        write_control(&mut c.tx, &start).await.unwrap();
        let initial = [next(&mut c.rx).await, next(&mut c.rx).await, next(&mut c.rx).await];
        assert!(initial.iter().any(|msg| matches!(msg, ControlMessage::CursorShape { .. })));
        assert!(initial.contains(&ControlMessage::CursorVisible { visible: true }));
        assert!(initial.contains(&position(-1, Some((123, 456)))));
        let movement = factory.cursor_position.lock().unwrap().clone().unwrap();
        let mut last_frame = None;
        for seq in 1..=12u64 {
            write_control(&mut c.tx, &control(true)).await.unwrap();
            write_control(&mut c.tx, &ControlMessage::Heartbeat { seq }).await.unwrap();
            assert_eq!(next(&mut c.rx).await, ControlMessage::HeartbeatAck { seq, video_recovering: false });
            // 控制中不回显位置。奇数轮移动光标，偶数轮保持原位，切回观看都要下发一次。
            let x = seq.div_ceil(2) as u32;
            if seq % 2 == 1 {
                movement.send_replace(Some((x as i32, 500)));
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let dg = c.conn.read_datagram().await.unwrap();
                    if let Ok(Datagram::VideoShard(shard)) = Datagram::decode(&dg)
                        && last_frame.is_none_or(|prev| shard.frame_id > prev)
                    {
                        last_frame = Some(shard.frame_id);
                        break;
                    }
                }
            }).await.expect("开关控制后没有新画面");
            write_control(&mut c.tx, &ControlMessage::Heartbeat { seq }).await.unwrap();
            assert_eq!(next(&mut c.rx).await, ControlMessage::HeartbeatAck { seq, video_recovering: false });
            write_control(&mut c.tx, &control(false)).await.unwrap();
            assert_eq!(next(&mut c.rx).await, position(-1, Some((x, 500))));
        }
        assert!(factory.cursor_embedded.lock().unwrap().is_empty());
        assert_eq!(*factory.created_cursor_embedded.lock().unwrap(), vec![false]);
        assert_eq!(factory.cursor_watchers.load(Ordering::Relaxed), 1);

        write_control(&mut c.tx, &ControlMessage::SetMonitor { monitor_index: 1 }).await.unwrap();
        assert_eq!(next(&mut c.rx).await, position(1, None));
        movement.send_replace(Some((-100, 10)));
        assert_eq!(next(&mut c.rx).await, position(1, Some((2460, 370))));
        assert_eq!(*factory.created_cursor_embedded.lock().unwrap(), vec![false, false]);
        c.conn.close(0u32.into(), b"bye");
        let summary = task.await.unwrap();
        assert_eq!(summary.rebuild_count, 1, "只允许切屏重建");
        assert_eq!(factory.cursor_watchers.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn cursor_mode_switches_capture_and_sends_shape() {
        async fn next_cursor_msgs(rx: &mut quinn::RecvStream, want: usize) -> Vec<ControlMessage> {
            let mut out = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(3);
            while out.len() < want && Instant::now() < deadline {
                if let Ok(Ok(msg)) =
                    tokio::time::timeout(Duration::from_millis(200), read_control(rx)).await
                    && matches!(
                        msg,
                        ControlMessage::CursorShape { .. } | ControlMessage::CursorVisible { .. }
                    )
                {
                    out.push(msg);
                }
            }
            out
        }

        let factory = Arc::new(MockFactory::default());
        factory.emit_frames.store(true, Ordering::Relaxed);
        let (calls, created, watchers) = (
            factory.cursor_embedded.clone(),
            factory.created_cursor_embedded.clone(),
            factory.cursor_watchers.clone(),
        );
        let (mut c, _host) = start(factory.clone(), HostSessionConfig::default()).await;
        write_control(
            &mut c.tx,
            &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 },
        )
        .await
        .unwrap();
        assert!(sees_video(&c.conn, Duration::from_secs(3)).await);
        assert_eq!(*created.lock().unwrap(), vec![true], "默认把光标画进视频");

        // 控制端改为本地绘制：管线关掉画面内光标，并收到当前形状与显隐
        write_control(&mut c.tx, &ControlMessage::SetCursorMode { embedded: false }).await.unwrap();
        let msgs = next_cursor_msgs(&mut c.rx, 2).await;
        assert_eq!(msgs.len(), 2);
        let ControlMessage::CursorShape { width, height, hot_x, hot_y, scale_percent, rgba_base64, .. } =
            &msgs[0]
        else {
            panic!("第一条应是光标形状: {:?}", msgs[0]);
        };
        let shape = stream_proto::CursorShape::from_message_fields(
            *width, *height, *hot_x, *hot_y, *scale_percent, rgba_base64,
        )
        .unwrap();
        assert_eq!((shape.width, shape.height, shape.hot_x, shape.scale_percent), (2, 1, 1, 175));
        assert_eq!(msgs[1], ControlMessage::CursorVisible { visible: true });
        assert!(factory.cursor_position.lock().unwrap().is_none(), "旧版控制端不能收到位置消息");
        assert_eq!(*calls.lock().unwrap(), vec![false]);
        assert_eq!(watchers.load(Ordering::Relaxed), 1);

        // 切屏重建管线时沿用当前模式
        write_control(&mut c.tx, &ControlMessage::SetMonitor { monitor_index: 1 }).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while created.lock().unwrap().len() < 2 && Instant::now() < deadline {
            write_control(&mut c.tx, &ControlMessage::Heartbeat { seq: 9 }).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(*created.lock().unwrap(), vec![true, false]);

        // 切回内嵌：重新把光标画进视频，并停止监视
        write_control(&mut c.tx, &ControlMessage::SetCursorMode { embedded: true }).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while watchers.load(Ordering::Relaxed) != 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(watchers.load(Ordering::Relaxed), 0);
        assert_eq!(calls.lock().unwrap().last(), Some(&true));
    }

    /// 停采集要等声卡，不能让会话所在的线程跟着等。
    #[tokio::test]
    async fn stopping_the_sound_capture_does_not_block_the_session() {
        struct SlowStop(std::sync::mpsc::Sender<()>);
        impl Drop for SlowStop {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_millis(300));
                let _ = self.0.send(());
            }
        }
        let (tx, stopped) = std::sync::mpsc::channel();
        let started = Instant::now();
        drop(AudioCapture(Some(Box::new(SlowStop(tx)))));
        assert!(started.elapsed() < Duration::from_millis(200), "{:?}", started.elapsed());
        tokio::task::spawn_blocking(move || stopped.recv_timeout(Duration::from_secs(5))).await.unwrap().expect("没有停掉");
    }

    #[tokio::test]
    async fn audio_starts_on_request_and_stops_when_disabled() {
        async fn audio_seqs(conn: &quinn::Connection, within: Duration) -> Vec<u32> {
            let mut seqs = Vec::new();
            let deadline = Instant::now() + within;
            while Instant::now() < deadline {
                if let Ok(Ok(dg)) =
                    tokio::time::timeout(Duration::from_millis(50), conn.read_datagram()).await
                    && let Ok(Datagram::Audio(pkt)) = Datagram::decode(&dg)
                {
                    assert_eq!(pkt.payload.len(), 120);
                    seqs.push(pkt.seq);
                }
            }
            seqs
        }

        let factory = Arc::new(MockFactory::default());
        let (mut c, host) = start(factory, HostSessionConfig::default()).await;
        write_control(
            &mut c.tx,
            &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 },
        )
        .await
        .unwrap();

        // 没要求之前不发声音
        assert!(audio_seqs(&c.conn, Duration::from_millis(200)).await.is_empty());

        write_control(&mut c.tx, &ControlMessage::SetAudio { enabled: true }).await.unwrap();
        let seqs = audio_seqs(&c.conn, Duration::from_millis(400)).await;
        assert!(seqs.len() >= 10, "只收到 {} 个音频包", seqs.len());
        assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "序号应连续递增: {seqs:?}");
        assert_eq!(seqs[0], 0);

        write_control(&mut c.tx, &ControlMessage::SetAudio { enabled: false }).await.unwrap();
        write_control(&mut c.tx, &ControlMessage::Heartbeat { seq: 1 }).await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        drain_datagrams(&c.conn).await;
        assert!(audio_seqs(&c.conn, Duration::from_millis(200)).await.is_empty());

        c.conn.close(0u32.into(), b"bye");
        let summary = host.await.unwrap();
        assert!(summary.audio_packets_sent >= seqs.len() as u64);
    }

    #[tokio::test]
    async fn audio_is_repeated_once_loss_is_reported() {
        let (mut c, host) = start_streaming(true).await;
        write_control(&mut c.tx, &ControlMessage::SetAudio { enabled: true }).await.unwrap();
        let count = async |conn: &quinn::Connection| {
            let mut seen = std::collections::BTreeMap::<u32, u32>::new();
            let end = tokio::time::Instant::now() + Duration::from_millis(500);
            while let Ok(Ok(data)) = tokio::time::timeout_at(end, conn.read_datagram()).await {
                if let Ok(Datagram::Audio(p)) = Datagram::decode(&data) {
                    *seen.entry(p.seq).or_default() += 1;
                }
            }
            seen
        };
        let clean = count(&c.conn).await;
        assert!(clean.len() > 10 && clean.values().all(|n| *n == 1), "{clean:?}");
        report_loss(&mut c).await;
        let lossy = count(&c.conn).await;
        // 开头是报告之前发的，最后几包的重复还没到
        let repeated = lossy.values().rev().skip(4).take(10).filter(|n| **n == 3).count();
        assert!(lossy.len() > 20 && repeated >= 8 && lossy.values().all(|n| *n <= 3), "{lossy:?}");

        // 流畅模式照样发三份，只是隔得更远
        write_control(&mut c.tx, &ControlMessage::SetLatencyMode { mode: LatencyMode::Smooth }).await.unwrap();
        count(&c.conn).await;
        report_loss(&mut c).await;
        let mut arrivals = std::collections::BTreeMap::<u32, Vec<Instant>>::new();
        let end = tokio::time::Instant::now() + Duration::from_millis(600);
        while let Ok(Ok(data)) = tokio::time::timeout_at(end, c.conn.read_datagram()).await {
            if let Ok(Datagram::Audio(p)) = Datagram::decode(&data) {
                arrivals.entry(p.seq).or_default().push(Instant::now());
            }
        }
        let spread: Vec<_> = arrivals.values().filter(|at| at.len() == 3).map(|at| at[2] - at[0]).collect();
        let far = spread.iter().filter(|d| **d >= Duration::from_millis(70)).count();
        assert!(spread.len() >= 20 && far * 10 >= spread.len() * 9, "{spread:?}");
        c.conn.close(0u32.into(), b"bye");
        host.await.unwrap();
    }

    /// 会话任务被中止（上层取消）后，后台任务（数据报接收、节拍器、控制流读取）也要跟着停，
    /// 不能拿着连接继续回 ClockPong、发视频。
    #[tokio::test]
    async fn background_tasks_stop_when_session_is_cancelled() {
        async fn pong_within(conn: &quinn::Connection, within: Duration) -> bool {
            let _ = conn.send_datagram(ClockPing { seq: 7, client_tx_us: 1 }.encode());
            let deadline = Instant::now() + within;
            while Instant::now() < deadline {
                match tokio::time::timeout(Duration::from_millis(100), conn.read_datagram()).await {
                    Ok(Ok(dg)) if matches!(Datagram::decode(&dg), Ok(Datagram::ClockPong(_))) => return true,
                    Ok(Err(_)) => return false,
                    _ => {}
                }
            }
            false
        }

        let factory = Arc::new(MockFactory::default());
        let (c, host_task) = start(factory, HostSessionConfig::default()).await;
        assert!(pong_within(&c.conn, Duration::from_secs(2)).await, "session should answer ClockPing");
        host_task.abort();
        let _ = host_task.await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!pong_within(&c.conn, Duration::from_millis(500)).await, "datagram task leaked after cancel");
    }

    #[tokio::test]
    async fn idle_timeout_follows_real_input_even_before_video_starts() {
        let (c, task) = start(Arc::new(MockFactory::default()), HostSessionConfig {
            idle_timeout: Some(Duration::from_millis(500)), ..Default::default()
        }).await;
        let mut input = c.conn.open_uni().await.unwrap();
        input.write_all(&[STREAM_TAG_INPUT]).await.unwrap();
        for x in 0..6 {
            input.write_all(&InputEvent::MouseMove { x, y: 1 }.encode()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        assert!(!task.is_finished());
        let summary = tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
        assert_eq!(summary.input_events, 6);
    }

    #[tokio::test]
    async fn stalled_first_frame_switches_wgc_to_dxgi() {
        let factory = Arc::new(MockFactory::default());
        let (mut c, task) = start(factory.clone(), HostSessionConfig {
            stall_timeout: Duration::from_millis(120), ..Default::default()
        }).await;
        write_control(&mut c.tx, &ControlMessage::StartStream {
            profile: VideoProfile::default(), monitor_index: -1,
        }).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while factory.created.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert_eq!(factory.created.lock().unwrap()[1].0, CaptureApi::Dxgi);
        c.conn.close(0u32.into(), b"done");
        assert!(task.await.unwrap().fell_back_to_dxgi);
    }

    #[tokio::test]
    async fn playback_is_relayed_only_to_clients_that_cannot_be_controlled() {
        for controller_only in [false, true] {
            let f = Arc::new(MockFactory::default());
            let caps = Capabilities { controller_only, ..Default::default() };
            let (mut c, _task, host_caps) = start_with(f.clone(), HostSessionConfig::default(), caps).await;
            assert_eq!(host_caps.platform, std::env::consts::OS);
            write_control(&mut c.tx, &ControlMessage::SetAudio { enabled: true }).await.unwrap();
            write_control(
                &mut c.tx,
                &ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 },
            )
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while f.audio_starts.load(Ordering::Relaxed) == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(*f.audio_relays.lock().unwrap(), [controller_only]);
        }
    }

    #[tokio::test]
    async fn stop_and_resume_manage_auxiliary_streams_and_refresh_audio_source() {
        async fn wait_for(counter: &AtomicUsize, value: usize) {
            tokio::time::timeout(Duration::from_secs(2), async {
                while counter.load(Ordering::Relaxed) != value {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.unwrap();
        }
        let f = Arc::new(MockFactory::default());
        let (mut c, _task) = start(f.clone(), HostSessionConfig::default()).await;
        let start = ControlMessage::StartStream { profile: VideoProfile::default(), monitor_index: -1 };
        write_control(&mut c.tx, &ControlMessage::SetAudio { enabled: true }).await.unwrap();
        write_control(&mut c.tx, &ControlMessage::SetCursorMode { embedded: false }).await.unwrap();
        write_control(&mut c.tx, &start).await.unwrap();
        wait_for(&f.cursor_watchers, 1).await;
        wait_for(&f.audio_starts, 1).await;
        f.audio_generation.store(1, Ordering::Relaxed);
        wait_for(&f.audio_starts, 2).await;
        write_control(&mut c.tx, &ControlMessage::StopStream).await.unwrap();
        wait_for(&f.cursor_watchers, 0).await;
        drain_datagrams(&c.conn).await;
        assert!(tokio::time::timeout(Duration::from_millis(100), c.conn.read_datagram()).await.is_err());
        write_control(&mut c.tx, &start).await.unwrap();
        wait_for(&f.cursor_watchers, 1).await;
        wait_for(&f.audio_starts, 3).await;
    }

    #[test]
    fn small_mtu_rejects_unrepresentable_keyframe_before_advancing_seq() {
        let mut seq = 9;
        let payload = video_payload_size(Some(VIDEO_HEADER_LEN + 64)).unwrap();
        assert!(packetize_bytes(1, 0, Codec::H264, true, Bytes::from(vec![1; 8192 * 64 + 1]), payload, stream_proto::fec::FecPlan::standard(true, false), &mut seq).is_err());
        assert_eq!(seq, 9);
    }
}
