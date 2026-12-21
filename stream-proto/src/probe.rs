//! 网络测试：在和串流完全相同的连接上（同样的打洞 / 局域网直连通道、同样的 QUIC 传输参数），
//! 用和视频分片一样大的数据报测往返延迟、上下行可用带宽和丢包，结果只给用户参考：
//! 不保存，也不作为任何功能（选档位、调码率）的依据。
//!
//! 流程由控制端主导：
//! 1. 控制端在控制流上发 `Hello { role: "probe" }`，主机回 [`ControlMessage::ProbeReady`]。
//!    旧版主机不认识这个角色，照常回 `HostState`，控制端据此提示“对方版本太旧”。
//! 2. 整个测试期间控制端每 [`PING_INTERVAL`] 发一个探测包，主机原样回送，用来画延迟曲线。
//!    前 [`IDLE_PHASE`] 不加负载，算空载延迟和丢包。
//! 3. 下行（主机 → 控制端，也就是画面的方向）：控制端一级一级地让主机按给定速率匀速发
//!    [`STEP_DURATION`] 的数据报，按收到的数量判断这一级“干不干净”（不丢包、收得到这么快、
//!    延迟没有明显上涨）。先按 [`RATE_LADDER_KBPS`] 翻倍往上找，第一次不干净后在最后一个干净的速率
//!    和它之间再二分 [`BISECT_STEPS`] 次。
//! 4. 上行（控制端 → 主机）：反过来，控制端发，问主机收到多少。
//!
//! 每测完一项，结果才算数：中途取消或断开时，没测完的项目就是“未测出”。

use tokio_util::task::AbortOnDropHandle;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use bytes::{BufMut, Bytes, BytesMut};

use crate::{
    chain::{ChainHop, LoopDetected},
    control::{ControlMessage, PROTOCOL_VERSION, read_control, write_control},
    profile::Capabilities,
};

/// 控制端 `Hello` 里表示“只做网络测试”的角色。
pub const PROBE_ROLE: &str = "probe";

// 数据报类型标记：和串流的数据报（0x01..0x06）错开
const KIND_PING: u8 = 0x20;
const KIND_PONG: u8 = 0x21;
const KIND_DATA: u8 = 0x22;
/// 探测包：类型 1 + 序号 4
const PING_LEN: usize = 5;
/// 测试数据包头：类型 1 + 级别 2 + 序号 4
const DATA_HEADER_LEN: usize = 7;
/// 测试数据包和视频分片一样大：视频包头 + 最大分片负载
const DATA_PACKET_LEN: usize = crate::datagram::VIDEO_HEADER_LEN + 1120;

/// 探测包的发送间隔
pub const PING_INTERVAL: Duration = Duration::from_millis(50);
/// 空载测延迟的时长
pub const IDLE_PHASE: Duration = Duration::from_secs(4);
/// 探测包这么久没回来算丢了
const PONG_TIMEOUT: Duration = Duration::from_secs(1);
/// 每一级发多久
const STEP_DURATION: Duration = Duration::from_secs(1);
/// 一级发完后再等这么久，让路上的包到齐再数
const STEP_GRACE: Duration = Duration::from_millis(300);
/// 一级发完后最多等这么久让发送队列排空
const DRAIN_LIMIT: Duration = Duration::from_secs(1);
/// 翻倍往上找的速率（kbps）
pub const RATE_LADDER_KBPS: [u32; 9] = [4_000, 8_000, 16_000, 32_000, 64_000, 128_000, 256_000, 512_000, 1_000_000];
/// 主机最多按这么快发
pub const MAX_RATE_KBPS: u32 = 1_000_000;
/// 第一次不干净之后再二分几次
const BISECT_STEPS: usize = 2;
/// 二分到比这还小的速率就不再细分
const MIN_BISECT_KBPS: u32 = 500;
/// 一级丢包低于这个比例才算干净（和自动调码率的“干净”一致）
const CLEAN_LOSS: f64 = 0.02;
/// 实际收到的速率至少要到目标的这个比例
const CLEAN_RATE_SHARE: f64 = 0.85;
/// 加负载后往返延迟比空载高出这么多，就算线路开始排队，这一级不干净
const RTT_RISE_LIMIT_MS: f64 = 30.0;
/// 主机端单次测试最多陪这么久
const SERVE_LIMIT: Duration = Duration::from_secs(150);
/// 主机端单级最多发这么久
const MAX_STEP_DURATION: Duration = Duration::from_secs(2);
/// 等对方回控制消息的时限
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// 下行和上行测试包的级别编号错开，日志里好分辨
const UP_STEP_BASE: u16 = 0x8000;

// ─── 结果 ─────────────────────────────────────────────────────────────────────

/// 测试进行到哪一项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProbePhase {
    #[default]
    Latency,
    Down,
    Up,
}

/// 延迟曲线上的一个点：测试开始后第几秒发的探测包、往返多久（丢了为 None）、当时在测哪一项。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RttSample {
    pub at_s: f32,
    pub rtt_ms: Option<f32>,
    pub phase: ProbePhase,
}

/// 空载延迟。
#[derive(Debug, Clone, PartialEq)]
pub struct LatencyStats {
    pub sent: u32,
    pub lost: u32,
    pub min_ms: f64,
    pub avg_ms: f64,
    pub max_ms: f64,
    /// 相邻两次往返时间之差的平均值
    pub jitter_ms: f64,
    /// 中位数，作为后面判断“延迟上涨”的基准
    pub median_ms: f64,
}

impl LatencyStats {
    pub fn loss_pct(&self) -> f64 {
        if self.sent == 0 { 0.0 } else { f64::from(self.lost) * 100.0 / f64::from(self.sent) }
    }
}

/// 带宽测试的一级。
#[derive(Debug, Clone, PartialEq)]
pub struct StepResult {
    pub target_kbps: u32,
    /// 交给连接发出去的包
    pub sent: u32,
    /// 发送队列满了、发送方自己没发的包
    pub own_drops: u32,
    pub received: u32,
    /// 实际收到的速率
    pub rx_kbps: u32,
    /// 这一级期间往返时间的中位数
    pub rtt_ms: Option<f64>,
    pub clean: bool,
}

impl StepResult {
    /// 路上丢的比例（发送方自己没发的不算）。
    pub fn loss(&self) -> f64 {
        if self.sent == 0 { 0.0 } else { 1.0 - (f64::from(self.received) / f64::from(self.sent)).min(1.0) }
    }
}

/// 一个方向的带宽。
#[derive(Debug, Clone, PartialEq)]
pub struct BandwidthStats {
    /// 能稳定跑到的速率：最快的那一级干净的实际收到速率。最低一级都不干净时为 None。
    pub stable_kbps: Option<u32>,
    /// 所有级别里实际收到的最快速率（可能伴随丢包和排队）
    pub peak_kbps: u32,
    /// 稳定速率那一级的往返延迟比空载高出多少
    pub loaded_rtt_rise_ms: Option<f64>,
    /// 稳定速率那一级的丢包（百分比）
    pub stable_loss_pct: Option<f64>,
    /// 最高一级（本机与对端上限的较小值）也干净，实际能力可能更高。
    pub hit_ceiling: bool,
    pub steps: Vec<StepResult>,
}

/// 到目前为止测出来的结果。某一项测完才会填上；没测完的是 None（“未测出”）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeResults {
    pub latency: Option<LatencyStats>,
    /// 主机 → 控制端（画面方向）
    pub down: Option<BandwidthStats>,
    /// 控制端 → 主机
    pub up: Option<BandwidthStats>,
    /// 测试包的实际大小（连接允许的数据报上限比视频包小时会跟着变小）
    pub packet_size: Option<usize>,
    pub rtt_samples: Vec<RttSample>,
}

/// 测试进度：正在测哪一项、一句说明、到目前为止的结果。
#[derive(Debug, Clone)]
pub struct ProbeProgress {
    pub phase: ProbePhase,
    pub detail: String,
    pub results: ProbeResults,
}

/// 速率的显示：1000 kbps 以上按 Mbps。
pub fn format_kbps(kbps: u32) -> String {
    if kbps >= 1_000 {
        let mbps = f64::from(kbps) / 1000.0;
        if mbps >= 100.0 { format!("{mbps:.0} Mbps") } else { format!("{mbps:.1} Mbps") }
    } else {
        format!("{kbps} kbps")
    }
}

// ─── 数据报 ───────────────────────────────────────────────────────────────────

fn encode_ping(seq: u32) -> Bytes {
    let mut buf = BytesMut::with_capacity(PING_LEN);
    buf.put_u8(KIND_PING);
    buf.put_u32(seq);
    buf.freeze()
}

fn ping_seq(data: &[u8]) -> Option<u32> {
    (data.len() >= PING_LEN).then(|| u32::from_be_bytes([data[1], data[2], data[3], data[4]]))
}

fn data_step(data: &[u8]) -> Option<u16> {
    (data.len() >= DATA_HEADER_LEN && data[0] == KIND_DATA).then(|| u16::from_be_bytes([data[1], data[2]]))
}

/// 这条连接上测试包能有多大：和视频包一样大，连接允许的上限更小时取上限。
fn packet_len(conn: &quinn::Connection) -> Result<usize> {
    let max = conn.max_datagram_size().context("对方不接收数据报，无法测试")?;
    let len = max.min(DATA_PACKET_LEN);
    if len < DATA_HEADER_LEN + 64 {
        bail!("连接允许的数据报只有 {max} 字节，太小，无法测试");
    }
    Ok(len)
}

/// 每一级收到的测试包：级别 → (包数, 字节数)。
type RxCounts = Arc<Mutex<HashMap<u16, (u32, u64)>>>;

fn count_data(counts: &RxCounts, data: &[u8]) {
    if let Some(step) = data_step(data) {
        let mut counts = counts.lock().unwrap_or_else(|e| e.into_inner());
        let entry = counts.entry(step).or_default();
        entry.0 = entry.0.saturating_add(1);
        entry.1 = entry.1.saturating_add(data.len() as u64);
    }
}

/// 一级发送的结果。
struct SendOutcome {
    sent: u32,
    own_drops: u32,
    duration_us: u64,
}

/// 按 `kbps` 匀速发 `duration` 的测试包（第 `step` 级），然后等发送队列排空。
///
/// 发送队列已经放不下时不往里塞（quinn 会丢掉最老的包，连带把探测包也挤掉），记为发送方自己没发。
async fn send_step(conn: &quinn::Connection, step: u16, kbps: u32, duration: Duration, full_space: usize) -> Result<SendOutcome> {
    let size = packet_len(conn)?;
    let pps = f64::from(kbps) * 1000.0 / 8.0 / size as f64;
    let total = ((pps * duration.as_secs_f64()).round() as u64).max(1);
    let mut template = vec![0x5au8; size];
    template[0] = KIND_DATA;
    template[1..3].copy_from_slice(&step.to_be_bytes());
    let drain = async || {
        let start = Instant::now();
        while conn.datagram_send_buffer_space() < full_space && start.elapsed() < DRAIN_LIMIT {
            if conn.close_reason().is_some() { break; }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    drain().await;
    if conn.datagram_send_buffer_space() + PING_LEN * 32 < full_space {
        return Ok(SendOutcome { sent: 0, own_drops: total as u32, duration_us: duration.as_micros() as u64 });
    }
    let burst = (64 * 1024 / size).max(1) as u64;

    let start = Instant::now();
    let (mut seq, mut sent, mut own_drops) = (0u64, 0u32, 0u32);
    loop {
        let due = ((start.elapsed().as_secs_f64() * pps) as u64 + 1).min(total);
        // 定时器粗粒度时分批追赶。每批主动让出，给 QUIC 驱动和探测回包执行机会。
        let batch_end = due.min(seq + burst);
        while seq < batch_end {
            if conn.datagram_send_buffer_space() < size {
                own_drops += 1;
            } else {
                let mut pkt = BytesMut::from(&template[..]);
                pkt[3..7].copy_from_slice(&(seq as u32).to_be_bytes());
                match conn.send_datagram(pkt.freeze()) {
                    Ok(()) => sent += 1,
                    Err(quinn::SendDatagramError::TooLarge) => own_drops += 1,
                    Err(err) => return Err(err).context("发送测试数据失败"),
                }
            }
            seq += 1;
        }
        if seq >= total {
            break;
        }
        if seq < due {
            tokio::task::yield_now().await;
        } else {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    drain().await;
    let duration_us = start.elapsed().max(duration).as_micros().max(1) as u64;

    Ok(SendOutcome { sent, own_drops, duration_us })
}

fn spawn_guarded<F>(fut: F) -> AbortOnDropHandle<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    AbortOnDropHandle::new(tokio::spawn(fut))
}

// ─── 主机端 ───────────────────────────────────────────────────────────────────

/// 主机端：控制端的 `Hello { role: "probe" }` 已经读到（`ctrl_tx` / `ctrl_rx` 是那条控制流），
/// 陪它测完。控制端断开时正常返回；最多陪 [`SERVE_LIMIT`]。
pub async fn serve(conn: quinn::Connection, ctrl_tx: quinn::SendStream, ctrl_rx: quinn::RecvStream) -> Result<()> {
    serve_limited(conn, ctrl_tx, ctrl_rx, MAX_RATE_KBPS).await
}

async fn serve_limited(
    conn: quinn::Connection,
    mut ctrl_tx: quinn::SendStream,
    mut ctrl_rx: quinn::RecvStream,
    max_kbps: u32,
) -> Result<()> {
    let max_kbps = max_kbps.clamp(1, MAX_RATE_KBPS);
    write_control(&mut ctrl_tx, &ControlMessage::ProbeReady { max_kbps }).await?;

    // 仅在测试开始、尚未发送数据报时读取一次。quinn 会预留数据报元数据空间。
    let full_space = conn.datagram_send_buffer_space();
    let counts: RxCounts = Arc::default();
    let _reader = {
        let conn = conn.clone();
        let counts = counts.clone();
        spawn_guarded(async move {
            while let Ok(data) = conn.read_datagram().await {
                match data.first() {
                    Some(&KIND_PING) if data.len() >= PING_LEN => {
                        let mut pong = BytesMut::from(&data[..PING_LEN]);
                        pong[0] = KIND_PONG;
                        let _ = conn.send_datagram(pong.freeze());
                    }
                    Some(&KIND_DATA) => count_data(&counts, &data),
                    _ => {}
                }
            }
        })
    };

    let session = async {
        loop {
            // QUIC keepalive can outlive a suspended controller. Legitimate
            // steps take at most two seconds and each exchanges a command.
            let Ok(Ok(msg)) = tokio::time::timeout(REPLY_TIMEOUT, read_control(&mut ctrl_rx)).await else {
                return Ok(());
            };
            match msg {
                ControlMessage::ProbeSend { step, kbps, duration_ms } => {
                    let kbps = kbps.clamp(1, max_kbps);
                    let duration = Duration::from_millis(u64::from(duration_ms)).min(MAX_STEP_DURATION);
                    let out = send_step(&conn, step, kbps, duration, full_space).await?;
                    diag::log!(
                        "probe-host: step={step} kbps={kbps} sent={} own_drops={}",
                        out.sent, out.own_drops
                    );
                    write_control(
                        &mut ctrl_tx,
                        &ControlMessage::ProbeSent {
                            step,
                            sent: out.sent,
                            own_drops: out.own_drops,
                            duration_us: out.duration_us,
                        },
                    )
                    .await?;
                }
                ControlMessage::ProbeCount { step } => {
                    let (received, bytes) = counts.lock().unwrap_or_else(|e| e.into_inner()).get(&step).copied().unwrap_or_default();
                    write_control(&mut ctrl_tx, &ControlMessage::ProbeCounted { step, received, bytes }).await?;
                }
                other => diag::warn!("probe-host: ignoring unexpected message {other:?}"),
            }
        }
    };
    match tokio::time::timeout(SERVE_LIMIT, session).await {
        Ok(res) => res,
        Err(_) => {
            diag::warn!("probe-host: test exceeded {SERVE_LIMIT:?}, ending it");
            Ok(())
        }
    }
}

// ─── 控制端 ───────────────────────────────────────────────────────────────────

/// 控制端两个后台任务（发探测包、收数据报）和测试流程共用的状态。
struct ClientShared {
    start: Instant,
    inner: Mutex<ClientInner>,
}

#[derive(Default)]
struct ClientInner {
    phase: ProbePhase,
    /// 还没回来的探测包：序号 → (发出时刻, 在 `samples` 里的位置)
    pending: HashMap<u32, (Instant, usize)>,
    samples: Vec<RttSample>,
}

impl ClientShared {
    fn set_phase(&self, phase: ProbePhase) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).phase = phase;
    }

    fn on_ping_sent(&self, seq: u32) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let sample = RttSample {
            at_s: now.saturating_duration_since(self.start).as_secs_f32(),
            rtt_ms: None,
            phase: inner.phase,
        };
        let idx = inner.samples.len();
        inner.samples.push(sample);
        inner.pending.insert(seq, (now, idx));
        // 早就超时的不再等
        inner.pending.retain(|_, (sent, _)| now.saturating_duration_since(*sent) <= PONG_TIMEOUT);
    }

    fn on_pong(&self, seq: u32, now: Instant) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((sent, idx)) = inner.pending.remove(&seq) {
            let rtt = now.saturating_duration_since(sent);
            if rtt <= PONG_TIMEOUT {
                inner.samples[idx].rtt_ms = Some(rtt.as_secs_f32() * 1000.0);
            }
        }
    }

    fn samples(&self) -> Vec<RttSample> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).samples.clone()
    }

    /// `phase` 期间发出的探测包是不是都有了结果（回来了或已超时）。
    fn settled(&self, phase: ProbePhase, now: Instant) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !inner
            .pending
            .values()
            .any(|(sent, idx)| inner.samples[*idx].phase == phase && now.saturating_duration_since(*sent) <= PONG_TIMEOUT)
    }

    /// 测试开始后 `from_s..to_s` 之间发出的探测包往返时间的中位数。
    fn rtt_median_between(&self, from_s: f32, to_s: f32) -> Option<f64> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut v: Vec<f64> = inner
            .samples
            .iter()
            .filter(|s| s.at_s >= from_s && s.at_s <= to_s)
            .filter_map(|s| s.rtt_ms.map(f64::from))
            .collect();
        median(&mut v)
    }

    fn elapsed_s(&self) -> f32 {
        self.start.elapsed().as_secs_f32()
    }
}

fn median(v: &mut [f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let mid = v.len() / 2;
    Some(if v.len().is_multiple_of(2) { (v[mid - 1] + v[mid]) / 2.0 } else { v[mid] })
}

/// 由空载期间的探测包算延迟统计。一个都没回来时为 None。
fn latency_stats(samples: &[RttSample]) -> Option<LatencyStats> {
    let idle: Vec<&RttSample> = samples.iter().filter(|s| s.phase == ProbePhase::Latency).collect();
    let rtts: Vec<f64> = idle.iter().filter_map(|s| s.rtt_ms.map(f64::from)).collect();
    if rtts.is_empty() {
        return None;
    }
    let sent = idle.len() as u32;
    let lost = sent - rtts.len() as u32;
    let min_ms = rtts.iter().copied().fold(f64::INFINITY, f64::min);
    let max_ms = rtts.iter().copied().fold(0.0, f64::max);
    let avg_ms = rtts.iter().sum::<f64>() / rtts.len() as f64;
    let jitter_ms = if rtts.len() >= 2 {
        rtts.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f64>() / (rtts.len() - 1) as f64
    } else {
        0.0
    };
    let median_ms = median(&mut rtts.clone()).unwrap_or(avg_ms);
    Some(LatencyStats { sent, lost, min_ms, avg_ms, max_ms, jitter_ms, median_ms })
}

/// 一级干不干净：路上几乎不丢、发送方没被迫少发、收得到这么快、延迟没有明显上涨。
fn judge_step(target_kbps: u32, sent: u32, own_drops: u32, received: u32, rx_kbps: u32, rtt_rise_ms: Option<f64>) -> bool {
    if sent == 0 || own_drops != 0 || received > sent {
        return false;
    }
    let loss = 1.0 - (f64::from(received) / f64::from(sent)).min(1.0);
    loss < CLEAN_LOSS
        && f64::from(rx_kbps) >= f64::from(target_kbps) * CLEAN_RATE_SHARE
        && rtt_rise_ms.is_some_and(|rise| rise < RTT_RISE_LIMIT_MS)
}

/// 找带宽的速率序列：先沿 [`RATE_LADDER_KBPS`] 翻倍，第一次不干净后二分 [`BISECT_STEPS`] 次。
#[derive(Debug, Default)]
struct RateSearch {
    // None 用于默认的本地上限。对端限额落在阶梯之间时额外测最后一级。
    limit: Option<u32>,
    ladder_idx: usize,
    /// 最快的干净速率
    clean: Option<u32>,
    /// 最慢的不干净速率
    dirty: Option<u32>,
    bisected: usize,
}

impl RateSearch {
    fn next(&self) -> Option<u32> {
        match self.dirty {
            None => {
                let limit = self.limit.unwrap_or(MAX_RATE_KBPS);
                if self.clean.is_some_and(|v| v >= limit) { return None; }
                RATE_LADDER_KBPS.get(self.ladder_idx).map(|&v| v.min(limit))
            }
            Some(dirty) => {
                if self.bisected >= BISECT_STEPS {
                    return None;
                }
                let lo = self.clean.unwrap_or(0);
                let mid = (lo + dirty) / 2;
                (mid >= MIN_BISECT_KBPS && mid > lo && mid < dirty).then_some(mid)
            }
        }
    }

    fn record(&mut self, kbps: u32, clean: bool) {
        if self.dirty.is_some() {
            self.bisected += 1;
        } else {
            self.ladder_idx += 1;
        }
        if clean {
            self.clean = Some(self.clean.map_or(kbps, |c| c.max(kbps)));
        } else {
            self.dirty = Some(self.dirty.map_or(kbps, |d| d.min(kbps)));
        }
    }

    /// 一级不干净都没碰到就把阶梯走完了
    fn hit_ceiling(&self) -> bool {
        self.dirty.is_none() && self.clean == Some(self.limit.unwrap_or(MAX_RATE_KBPS))
    }
}

fn bandwidth_stats(steps: Vec<StepResult>, search: &RateSearch, idle_median: Option<f64>) -> BandwidthStats {
    let best = steps.iter().filter(|s| s.clean).max_by_key(|s| s.target_kbps);
    BandwidthStats {
        stable_kbps: best.map(|s| s.rx_kbps),
        peak_kbps: steps.iter().map(|s| s.rx_kbps).max().unwrap_or(0),
        loaded_rtt_rise_ms: best.and_then(|s| Some((s.rtt_ms? - idle_median?).max(0.0))),
        stable_loss_pct: best.map(|s| s.loss() * 100.0),
        hit_ceiling: search.hit_ceiling(),
        steps,
    }
}

fn rx_kbps(bytes: u64, duration_us: u64) -> u32 {
    bytes.saturating_mul(8_000).checked_div(duration_us).map_or(0, |k| k.min(u64::from(u32::MAX)) as u32)
}

/// 控制端：在已经连上的连接上做一次完整测试。
///
/// 每测完一项（以及测试过程中）都会调用 `progress`，带上到目前为止的结果；调用方被取消（丢弃这个
/// future）或出错时，最后一次进度里的结果就是已经测出的部分。
///
/// `chain` / `allow_loop` 同串流的 `Hello`：主机发现绕回了自己时返回 [`LoopDetected`] 错误。
pub async fn run_client(
    conn: &quinn::Connection,
    chain: &[ChainHop],
    allow_loop: bool,
    progress: &(dyn Fn(ProbeProgress) + Send + Sync),
) -> Result<ProbeResults> {
    let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await.context("打开控制流失败")?;
    write_control(
        &mut ctrl_tx,
        &ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: PROBE_ROLE.into(),
            capabilities: Capabilities::default(),
            chain: chain.to_vec(),
            allow_loop,
        },
    )
    .await
    .context("发送测试请求失败")?;
    let limit = match tokio::time::timeout(REPLY_TIMEOUT, read_control(&mut ctrl_rx)).await {
        Ok(Ok(ControlMessage::ProbeReady { max_kbps })) => {
            anyhow::ensure!(max_kbps > 0, "对端测速上限为零");
            max_kbps.min(MAX_RATE_KBPS)
        }
        Ok(Ok(ControlMessage::LoopDetected { path })) => return Err(LoopDetected { path }.into()),
        Ok(Ok(ControlMessage::HostState { .. })) => {
            bail!("对方的 GGYC 版本较旧，不支持网络测试，请先把对方升级到最新版")
        }
        Ok(Ok(other)) => bail!("对方的回应不对：{other:?}"),
        Ok(Err(err)) => return Err(err).context("对方没有接受测试"),
        Err(_) => bail!("等对方回应超时"),
    };

    let shared = Arc::new(ClientShared {
        start: Instant::now(),
        inner: Mutex::new(ClientInner::default()),
    });
    // 仅在测试开始、尚未发送数据报时读取一次。quinn 会预留数据报元数据空间。
    let full_space = conn.datagram_send_buffer_space();
    let counts: RxCounts = Arc::default();
    let mut results = ProbeResults { packet_size: Some(packet_len(conn)?), ..Default::default() };

    let _reader = {
        let conn = conn.clone();
        let shared = shared.clone();
        let counts = counts.clone();
        spawn_guarded(async move {
            while let Ok(data) = conn.read_datagram().await {
                match data.first() {
                    Some(&KIND_PONG) => {
                        if let Some(seq) = ping_seq(&data) {
                            shared.on_pong(seq, Instant::now());
                        }
                    }
                    Some(&KIND_DATA) => count_data(&counts, &data),
                    _ => {}
                }
            }
        })
    };
    let _pinger = {
        let conn = conn.clone();
        let shared = shared.clone();
        spawn_guarded(async move {
            let mut tick = tokio::time::interval(PING_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut seq = 0u32;
            loop {
                tick.tick().await;
                shared.on_ping_sent(seq);
                if conn.send_datagram(encode_ping(seq)).is_err() {
                    break;
                }
                seq = seq.wrapping_add(1);
            }
        })
    };
    let report = |phase: ProbePhase, detail: String, results: &mut ProbeResults| {
        results.rtt_samples = shared.samples();
        progress(ProbeProgress { phase, detail, results: results.clone() });
    };

    // 1. 空载延迟
    let idle_end = Instant::now() + IDLE_PHASE;
    while Instant::now() < idle_end {
        report(ProbePhase::Latency, "正在测往返延迟（不加负载）…".into(), &mut results);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    shared.set_phase(ProbePhase::Down);
    let settle_start = Instant::now();
    while !shared.settled(ProbePhase::Latency, Instant::now()) && settle_start.elapsed() < PONG_TIMEOUT {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    results.latency = latency_stats(&shared.samples());
    let idle_median = results.latency.as_ref().map(|l| l.median_ms);
    if results.latency.is_none() {
        bail!("探测包一个都没有回来，这条线路几乎不通");
    }
    report(ProbePhase::Down, "延迟已测完，准备测下行带宽…".into(), &mut results);

    // 2. 下行：主机发，本机数
    let mut search = RateSearch { limit: Some(limit), ..Default::default() };
    let mut steps = Vec::new();
    let mut step: u16 = 0;
    while let Some(kbps) = search.next() {
        report(ProbePhase::Down, format!("正在测下行带宽：对方按 {} 发送…", format_kbps(kbps)), &mut results);
        let from_s = shared.elapsed_s();
        write_control(
            &mut ctrl_tx,
            &ControlMessage::ProbeSend { step, kbps, duration_ms: STEP_DURATION.as_millis() as u32 },
        )
        .await?;
        let (sent, own_drops, duration_us) =
            match tokio::time::timeout(STEP_DURATION + REPLY_TIMEOUT, read_control(&mut ctrl_rx)).await {
                Ok(Ok(ControlMessage::ProbeSent { step: s, sent, own_drops, duration_us })) if s == step => {
                    (sent, own_drops, duration_us.max(STEP_DURATION.as_micros() as u64))
                }
                Ok(Ok(other)) => bail!("对方的回应不对：{other:?}"),
                Ok(Err(err)) => return Err(err).context("测下行带宽时连接断开"),
                Err(_) => bail!("测下行带宽时等对方回应超时"),
            };
        let to_s = shared.elapsed_s();
        tokio::time::sleep(STEP_GRACE).await;
        let (received, bytes) = counts.lock().unwrap_or_else(|e| e.into_inner()).get(&step).copied().unwrap_or_default();
        let result = finish_step(kbps, sent, own_drops, received, rx_kbps(bytes, duration_us), shared.rtt_median_between(from_s, to_s), idle_median);
        diag::log!("probe: down step={step} {result:?}");
        search.record(kbps, result.clean);
        steps.push(result);
        step += 1;
    }
    results.down = Some(bandwidth_stats(steps, &search, idle_median));
    shared.set_phase(ProbePhase::Up);
    report(ProbePhase::Up, "下行已测完，准备测上行带宽…".into(), &mut results);

    // 3. 上行：本机发，问主机收到多少
    let mut search = RateSearch { limit: Some(limit), ..Default::default() };
    let mut steps = Vec::new();
    let mut step: u16 = UP_STEP_BASE;
    while let Some(kbps) = search.next() {
        report(ProbePhase::Up, format!("正在测上行带宽：本机按 {} 发送…", format_kbps(kbps)), &mut results);
        let from_s = shared.elapsed_s();
        let out = send_step(conn, step, kbps, STEP_DURATION, full_space).await?;
        let to_s = shared.elapsed_s();
        tokio::time::sleep(STEP_GRACE).await;
        write_control(&mut ctrl_tx, &ControlMessage::ProbeCount { step }).await?;
        let (received, bytes) = match tokio::time::timeout(REPLY_TIMEOUT, read_control(&mut ctrl_rx)).await {
            Ok(Ok(ControlMessage::ProbeCounted { step: s, received, bytes })) if s == step => (received, bytes),
            Ok(Ok(other)) => bail!("对方的回应不对：{other:?}"),
            Ok(Err(err)) => return Err(err).context("测上行带宽时连接断开"),
            Err(_) => bail!("测上行带宽时等对方回应超时"),
        };
        let result = finish_step(
            kbps,
            out.sent,
            out.own_drops,
            received,
            rx_kbps(bytes, out.duration_us),
            shared.rtt_median_between(from_s, to_s),
            idle_median,
        );
        diag::log!("probe: up step={step} {result:?}");
        search.record(kbps, result.clean);
        steps.push(result);
        step += 1;
    }
    results.up = Some(bandwidth_stats(steps, &search, idle_median));
    report(ProbePhase::Up, "测试完成".into(), &mut results);
    Ok(results)
}

fn finish_step(
    target_kbps: u32,
    sent: u32,
    own_drops: u32,
    received: u32,
    rx_kbps: u32,
    rtt_ms: Option<f64>,
    idle_median: Option<f64>,
) -> StepResult {
    let rise = rtt_ms.zip(idle_median).map(|(r, idle)| r - idle);
    StepResult {
        target_kbps,
        sent,
        own_drops,
        received,
        rx_kbps,
        rtt_ms,
        clean: judge_step(target_kbps, sent, own_drops, received, rx_kbps, rise),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quic::{LanServer, connect_lan};

    #[test]
    fn rate_search_climbs_then_bisects() {
        let mut s = RateSearch::default();
        // 线路 45 Mbps：4..32 干净，64 不干净，然后在 32..64 之间二分两次
        let capacity = 45_000;
        let mut tried = Vec::new();
        while let Some(kbps) = s.next() {
            tried.push(kbps);
            s.record(kbps, kbps <= capacity);
        }
        assert_eq!(tried, vec![4_000, 8_000, 16_000, 32_000, 64_000, 48_000, 40_000]);
        assert_eq!(s.clean, Some(40_000));
        assert!(!s.hit_ceiling());
    }

    #[test]
    fn rate_search_reports_ceiling_and_floor() {
        let mut s = RateSearch::default();
        while let Some(kbps) = s.next() {
            s.record(kbps, true);
        }
        assert!(s.hit_ceiling());
        assert_eq!(s.clean, Some(MAX_RATE_KBPS));

        // 最低一级都不干净：往下二分到 2 Mbps、1 Mbps
        let mut s = RateSearch::default();
        let mut tried = Vec::new();
        while let Some(kbps) = s.next() {
            tried.push(kbps);
            s.record(kbps, false);
        }
        assert_eq!(tried, vec![4_000, 2_000, 1_000]);
        assert_eq!(s.clean, None);
    }

    #[test]
    fn step_judgement() {
        // 干净
        assert!(judge_step(10_000, 1000, 0, 995, 9_900, Some(3.0)));
        // 丢包
        assert!(!judge_step(10_000, 1000, 0, 950, 9_500, Some(3.0)));
        // 发送方被迫少发
        assert!(!judge_step(10_000, 900, 100, 900, 9_000, None));
        // 收得太慢
        assert!(!judge_step(10_000, 1000, 0, 1000, 7_000, None));
        // 延迟明显上涨（排队）
        assert!(!judge_step(10_000, 1000, 0, 1000, 10_000, Some(45.0)));
    }

    #[test]
    fn latency_stats_count_losses_and_jitter() {
        let s = |rtt: Option<f32>| RttSample { at_s: 0.0, rtt_ms: rtt, phase: ProbePhase::Latency };
        let samples = vec![s(Some(10.0)), s(Some(12.0)), s(None), s(Some(11.0)), RttSample { at_s: 5.0, rtt_ms: Some(90.0), phase: ProbePhase::Down }];
        let stats = latency_stats(&samples).unwrap();
        assert_eq!((stats.sent, stats.lost), (4, 1));
        assert_eq!(stats.min_ms, 10.0);
        assert_eq!(stats.max_ms, 12.0);
        assert!((stats.avg_ms - 11.0).abs() < 1e-9);
        assert!((stats.jitter_ms - 1.5).abs() < 1e-9);
        assert_eq!(stats.median_ms, 11.0);
    }

    #[test]
    fn rate_formatting() {
        assert_eq!(format_kbps(800), "800 kbps");
        assert_eq!(format_kbps(45_300), "45.3 Mbps");
        assert_eq!(format_kbps(512_000), "512 Mbps");
    }

    #[tokio::test]
    async fn stalled_probe_releases_host_while_quic_is_still_alive() {
        let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let host = async {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (tx, mut rx) = conn.accept_bi().await.unwrap();
            let _ = read_control(&mut rx).await.unwrap();
            let started = Instant::now();
            serve(conn.clone(), tx, rx).await.unwrap();
            assert!(started.elapsed() >= REPLY_TIMEOUT);
            assert!(conn.close_reason().is_none());
        };
        let controller = async {
            let (_ep, conn) = connect_lan(addr).await.unwrap();
            let (mut tx, mut rx) = conn.open_bi().await.unwrap();
            write_control(&mut tx, &ControlMessage::Hello {
                protocol_version: PROTOCOL_VERSION, role: PROBE_ROLE.into(),
                capabilities: Capabilities::default(), chain: Vec::new(), allow_loop: false,
            }).await.unwrap();
            assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::ProbeReady { .. }));
            // No commands, FIN or explicit connection close.
            std::future::pending::<()>().await;
        };
        tokio::select! {
            res = tokio::time::timeout(REPLY_TIMEOUT + Duration::from_secs(3), host) => res.unwrap(),
            _ = controller => unreachable!(),
        }
    }

    /// 本机回环上跑一次完整测试：各项都测得出，回环带宽应当能跑满不少级。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn full_probe_over_loopback() {
        let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let host = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (tx, mut rx) = conn.accept_bi().await.unwrap();
            let hello = read_control(&mut rx).await.unwrap();
            assert!(matches!(hello, ControlMessage::Hello { ref role, .. } if role == PROBE_ROLE));
            serve(conn, tx, rx).await.unwrap();
        });

        let (ep, conn) = connect_lan(addr).await.unwrap();
        let last = Arc::new(Mutex::new(None::<ProbeProgress>));
        let last_c = last.clone();
        let results = run_client(&conn, &[], false, &move |p| *last_c.lock().unwrap() = Some(p)).await.unwrap();
        conn.close(0u32.into(), b"done");
        ep.wait_idle().await;
        host.await.unwrap();

        let latency = results.latency.as_ref().unwrap();
        assert!(latency.sent >= 70, "{latency:?}");
        let down = results.down.as_ref().unwrap();
        let up = results.up.as_ref().unwrap();
        assert!(down.stable_kbps.unwrap_or(0) >= 16_000, "{down:?}");
        assert!(up.stable_kbps.unwrap_or(0) >= 16_000, "{up:?}");
        assert_eq!(results.packet_size, Some(DATA_PACKET_LEN));
        assert!(results.rtt_samples.iter().any(|s| s.phase == ProbePhase::Down));
        assert_eq!(last.lock().unwrap().as_ref().unwrap().results, results);
    }

    /// 旧版主机回 `HostState`：控制端要报“对方版本太旧”。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn both_directions_use_the_hosts_advertised_ceiling() {
        const LIMIT: u32 = 2500;
        let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let host = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (tx, mut rx) = conn.accept_bi().await.unwrap();
            assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
            serve_limited(conn, tx, rx, LIMIT).await.unwrap();
        });
        let (ep, conn) = connect_lan(addr).await.unwrap();
        let results = run_client(&conn, &[], false, &|_| {}).await.unwrap();
        conn.close(0u32.into(), b"done");
        ep.wait_idle().await;
        host.await.unwrap();
        for direction in [results.down, results.up] {
            let steps = direction.unwrap().steps;
            assert_eq!(steps[0].target_kbps, LIMIT);
            assert!(steps.iter().all(|step| step.target_kbps <= LIMIT));
        }
    }

    #[tokio::test]
    async fn old_host_is_reported() {
        let err = rejected_handshake(ControlMessage::HostState {
            monitors: vec![],
            active_monitor: 0,
            active_profile: Default::default(),
            capabilities: Default::default(),
        }).await;
        assert!(format!("{err:#}").contains("版本较旧"), "{err:#}");
    }

    #[tokio::test]
    async fn loop_and_unusable_probe_limits_stop_before_sending_data() {
        let err = rejected_handshake(ControlMessage::LoopDetected { path: vec!["A".into(), "B\nC".into(), "A".into()] }).await;
        let found = err.downcast_ref::<LoopDetected>().unwrap();
        assert_eq!(found.path, ["A", "B C", "A"]);
        let err = rejected_handshake(ControlMessage::ProbeReady { max_kbps: 0 }).await;
        assert!(err.to_string().contains("上限为零"));
    }

    async fn rejected_handshake(reply: ControlMessage) -> anyhow::Error {
        let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let host = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
            let _ = read_control(&mut rx).await.unwrap();
            write_control(&mut tx, &reply).await.unwrap();
            let _ = conn.closed().await;
        });
        let (ep, conn) = connect_lan(addr).await.unwrap();
        let err = run_client(&conn, &[], false, &|_| {}).await.unwrap_err();
        conn.close(0u32.into(), b"done");
        ep.wait_idle().await;
        host.await.unwrap();
        err
    }
}

#[cfg(test)]
mod review_regressions {
    use super::*;

    #[test]
    fn review_no_loaded_pong() {
        let result = finish_step(32_000, 3484, 0, 3484, 31997, None, Some(12.0));
        assert!(
            !result.clean,
            "missing every loaded RTT sample was still classified clean: {result:?}"
        );
    }
    #[test]
    fn review_probe_queue_capacity() {
        let result = finish_step(32_000, 3450, 34, 3450, 31685, Some(13.0), Some(12.0));
        assert!(!result.clean, "local drops were classified clean: {result:?}");
    }

    #[test]
    fn respects_remote_ceiling_and_rejects_bad_counts() {
        assert!(!judge_step(1000, u32::MAX, 1, 1, 1000, Some(0.0)));
        let mut search = RateSearch {limit: Some(6000), ..Default::default()};
        assert_eq!(search.next(), Some(4000));
        search.record(4000, true);
        assert_eq!(search.next(), Some(6000));
        search.record(6000, true);
        assert!(search.hit_ceiling());
        assert_eq!(search.next(), None);
    }

}
