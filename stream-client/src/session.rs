//! 控制端 QUIC 会话：握手、时钟同步、重组/FEC/NACK、解码调度与统计汇总。

use tokio_util::task::AbortOnDropHandle;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::Serialize;
use stream_proto::{
    Capabilities, ClockSync, Codec, CompletedFrame, ControlMessage, CursorShape, Datagram, FrameReassembler,
    InputEvent, LatencyMode,
    MonitorInfo, VideoProfile, choose_codec,
    clock::MonotonicClock,
    control::{PROTOCOL_VERSION, read_control, write_control},
    input::{INPUT_EVENT_LEN, STREAM_TAG_INPUT},
    loop_watch::LoopWatch,
    netsim::{self, NetworkSim, SimHandle},
};
use tokio::sync::{Notify, mpsc};

use crate::{HudSnapshot, RemoteCursorPosition, RouteKind, UiAction, VideoSink, fallback::ResolutionFallback, playout::PlayoutClock};

/// 心跳与对时探测共用这个节拍（需求：两者都是每 500ms 一次）
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);
const HUD_INTERVAL: Duration = Duration::from_millis(250);
/// 取解码结果、处理窗口事件的节拍
const DECODE_TICK: Duration = Duration::from_millis(10);
const KEYFRAME_STALL_THRESHOLD: Duration = Duration::from_millis(150);
const KEYFRAME_COOLDOWN: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub struct ClientOptions {
    pub desired_profile: VideoProfile,
    pub desired_monitor: i32,
    pub jitter_ms: u64,
    pub simulated_loss: f64,
    pub max_frames: Option<u64>,
    pub switch_schedule: Vec<(u64, VideoProfile)>,
    /// 分辨率 / 帧率上限；其中的 `codecs` 会被解码后端实际支持的格式覆盖
    pub capabilities: Capabilities,
    /// 指定编码；`None` 表示自动（局域网 H.264，公网优先 HEVC）。对方不支持时退回自动。
    pub preferred_codec: Option<Codec>,
    pub show_present_row: bool,
    /// 是否让主机传输系统声音（需要后端实现 `push_audio`）
    pub audio: bool,
    /// 是否让分辨率跟随主机当前显示器的实际高度（不放大超过主机屏幕）
    pub follow_host_resolution: bool,
    /// 线路太窄、关键帧怎么也收不齐时，临时降一档分辨率，线路恢复后再升回去。
    /// 会话中也可以用 [`UiAction::SetAutoResolution`] 改。
    pub auto_resolution: bool,
    /// 测试用：在本机模拟延迟、丢包和限速。会话中也可以用 [`UiAction::SetNetworkSim`] 改。
    pub network_sim: NetworkSim,
    /// 测试用：开流前让主机换成这个编码器（主机 `Capabilities::encoders` 里的 id）。
    /// 会话中也可以用 [`UiAction::SetEncoder`] 改。
    pub encoder: Option<String>,
    /// 延迟模式（见 [`LatencyMode`]）。会话中也可以用 [`UiAction::SetLatencyMode`] 改。
    pub latency_mode: LatencyMode,
    /// 测试用：每个收到的数据报随机多等 0 到这么多毫秒再处理（不打乱顺序），模拟网络抖动。0 为不模拟。
    pub simulated_jitter_ms: u32,
    /// 声音相对画面的偏移（毫秒，正数声音更晚）。会话中也可以用 [`UiAction::SetAudioOffset`] 改。
    pub audio_offset_ms: i32,
    /// 用户在会话里改了分辨率、帧率、画质、声音偏移时通知（图形界面用来按设备记住）。
    pub on_user_settings: Option<crate::UserSettingsCallback>,
    /// 控制链（见 `stream_proto::chain`）：正在控制本机的那一串设备加上本机。空表示不做回环检测
    pub chain: Vec<stream_proto::ChainHop>,
    /// 用户已经确认过：是回环也照样连
    pub allow_loop: bool,
    /// 是否允许本次会话协商剪贴板同步（仅已配对设备才应开启）。
    pub allow_clipboard: bool,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            desired_profile: VideoProfile::default(),
            desired_monitor: -1,
            jitter_ms: 30,
            simulated_loss: 0.0,
            max_frames: None,
            switch_schedule: Vec::new(),
            capabilities: Capabilities::default(),
            preferred_codec: None,
            show_present_row: false,
            audio: false,
            follow_host_resolution: false,
            auto_resolution: true,
            network_sim: NetworkSim::default(),
            encoder: None,
            latency_mode: LatencyMode::LowLatency,
            simulated_jitter_ms: 0,
            audio_offset_ms: 0,
            on_user_settings: None,
            chain: Vec::new(),
            allow_loop: false,
            allow_clipboard: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ClientSessionSummary {
    pub frames_delivered: u64,
    pub frames_decoded: u64,
    pub frames_dropped: u64,
    /// 丢帧后等关键帧期间跳过、未送解码的完整帧
    pub frames_skipped: u64,
    pub packets_received: u64,
    pub packets_lost_raw: u64,
    pub packets_recovered_fec: u64,
    pub packets_recovered_rtx: u64,
    pub net_loss_pct: Option<f64>,
    pub final_loss_pct: Option<f64>,
    pub rx_mbps: f64,
    pub capture_ms_median: Option<f64>,
    pub encode_ms_median: Option<f64>,
    pub decode_ms_median: Option<f64>,
    pub decode_ms_p95: Option<f64>,
    pub capture_to_decode_ms_median: Option<f64>,
    pub capture_to_decode_ms_p95: Option<f64>,
    pub rtt_ms_median: Option<f64>,
    pub decode_to_present_ms_median: Option<f64>,
    pub longest_decoded_gap_ms: f64,
    pub freeze_over_100ms_count: u64,
    pub keyframe_requests_sent: u64,
    /// 发给主机的键鼠事件数（连续的鼠标移动合并后）
    pub input_events_sent: u64,
    /// 主机那边收得太慢、发送队列满了被丢掉的键鼠事件数（优先丢鼠标移动）
    pub input_events_dropped: u64,
    /// 收到的音频帧数（每帧 10 ms）与按序号算出的丢失帧数
    pub audio_packets_received: u64,
    pub audio_packets_lost: u64,
    /// 会话实际走的网络线路
    pub route_kind: RouteKind,
    /// 会话结束时的视频档位描述
    pub active_profile_label: String,
    /// 会话持续时长（秒）
    pub duration_secs: u64,
    /// 会话是否由用户主动关闭（用于区分正常退出与异常断线）
    pub user_closed: bool,
    /// 会话是否由主机那边主动结束（被控端点了断开等）。这种情况控制端不应自动重连。
    pub host_ended: bool,
    /// 会话循环处理一件事超过 100 毫秒的次数
    pub loop_blocked: u64,
    /// 会话循环超过 100 毫秒没轮到运行的次数
    pub loop_unscheduled: u64,
}

/// 画面要重新开始（换了屏幕、帧率、编码等）：之前失败的关键帧和停住的时间都不算数，
/// 否则刚换完又会自动降一档。临时降过档的，以后仍会升回用户要的分辨率，只是重新等。
fn forget_failures(fallback: &mut ResolutionFallback, reassembler: &mut FrameReassembler, frozen_from: &mut Instant) {
    fallback.picture_restarted();
    reassembler.forget_failed_keyframes();
    *frozen_from = Instant::now();
}

/// 用户自己选了分辨率：连临时降档也一起作废，以现在选的为准。
fn restart_fallback(fallback: &mut ResolutionFallback, reassembler: &mut FrameReassembler, frozen_from: &mut Instant) {
    fallback.reset();
    forget_failures(fallback, reassembler, frozen_from);
}

/// 根据主机当前显示器的物理像素高度，挑出不超过它的最高支持档位（避免把小屏幕放大后再传）。
pub fn follow_host_height(monitors: &[MonitorInfo], active_monitor: i32) -> u16 {
    let target = source_monitor(monitors, active_monitor).map_or(1080, |m| m.height);
    if target >= 2160 {
        2160
    } else if target >= 1440 {
        1440
    } else if target >= 1080 {
        1080
    } else {
        720
    }
}

/// 被串流的显示器，序号 -1 表示主屏。
fn source_monitor(monitors: &[MonitorInfo], active_monitor: i32) -> Option<&MonitorInfo> {
    monitors
        .iter()
        .find(|m| i64::from(m.index) == i64::from(active_monitor))
        .or_else(|| monitors.iter().find(|m| m.is_primary))
        .or_else(|| monitors.first())
}

/// 与主机 resolve_monitor 一致，失效的序号会回退到 -1。否则主机发来的主屏
/// 光标位置会被误当成切屏前的旧消息。
fn requested_monitor(monitors: &[MonitorInfo], index: i32) -> i32 {
    if monitors.iter().any(|m| i64::from(m.index) == i64::from(index)) { index } else { -1 }
}

fn source_width_px(monitors: &[MonitorInfo], active_monitor: i32) -> u32 {
    source_monitor(monitors, active_monitor).map_or(0, |m| m.width)
}

fn control_message(enabled: bool, cursor_position: bool) -> ControlMessage {
    if cursor_position {
        ControlMessage::SetControl { enabled }
    } else {
        ControlMessage::SetCursorMode { embedded: !enabled }
    }
}

fn codec_list(codecs: &[Codec]) -> String {
    codecs.iter().map(|c| c.label()).collect::<Vec<_>>().join(" / ")
}

/// 告诉界面用户改了要记住的设置。`profile` 是用户要的档位，不是临时调低后正在用的。
fn notify_user_settings(opts: &ClientOptions, follow_host: bool, auto_resolution: bool, profile: VideoProfile, audio_offset_ms: i32) {
    if let Some(cb) = &opts.on_user_settings {
        (cb.0)(crate::UserSettings {
            follow_host_resolution: follow_host,
            auto_resolution,
            height: profile.height,
            fps: profile.fps,
            quality: profile.quality,
            audio_offset_ms,
        });
    }
}

/// 换档位并设屏障：主机答复随后的心跳之前，它报来的旧档位不覆盖现在的。
async fn send_profile(tx: &mut quinn::SendStream, barrier: &mut Option<u64>, hb_seq: u64, profile: VideoProfile) -> Result<()> {
    *barrier = Some(hb_seq);
    write_control(tx, &ControlMessage::SetProfile { profile }).await
}

/// 把收齐的帧交给后端：均衡、流畅模式下按播放缓冲算出的时刻准点送（见 [`PlayoutClock`]）。
fn deliver(
    sink: &mut dyn VideoSink,
    playout: &mut PlayoutClock,
    clock_sync: &ClockSync,
    clock: &MonotonicClock,
    height: u16,
    frames: Vec<CompletedFrame>,
) -> Result<()> {
    if !frames.is_empty() {
        sink.set_video_height(height);
    }
    for f in frames {
        let transit = clock_sync.elapsed_since_host_capture_ms(f.capture_ts_us, clock.now_us());
        let due = playout.schedule(Instant::now(), transit);
        sink.push_encoded_at(&f, due)?;
    }
    Ok(())
}

/// 补发最多等多久：低延迟模式就是 `base_ms`；有播放缓冲时再加上缓冲，
/// 缺了包的帧多等一会儿补发，赶在它该显示之前补齐就行。
fn jitter_timeout(base_ms: u64, playout: &PlayoutClock) -> Duration {
    Duration::from_millis(base_ms) + playout.delay().unwrap_or_default()
}

/// 测试用的模拟抖动：一个任务收数据报、记下到达时刻，另一个任务按“到达 + 随机 0..max 毫秒”
/// 放行（不早于上一个，所以不乱序，相当于一条忽长忽短的排队）。
fn spawn_jitter_sim(conn: quinn::Connection, max_ms: u32) -> JitterSim {
    let (arrive_tx, mut arrive_rx) = mpsc::channel::<(Instant, bytes::Bytes)>(4096);
    let (out_tx, out_rx) = mpsc::channel::<bytes::Bytes>(4096);
    let reader = AbortOnDropHandle::new(tokio::spawn(async move {
        while let Ok(dg) = conn.read_datagram().await {
            if arrive_tx.send((Instant::now(), dg)).await.is_err() {
                break;
            }
        }
    }));
    let releaser = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut prng = SplitMix64(0x5eed_0f71_77e5);
        let mut last = Instant::now();
        while let Some((at, dg)) = arrive_rx.recv().await {
            let release = (at + Duration::from_secs_f64(prng.next_f64() * f64::from(max_ms) / 1000.0)).max(last);
            last = release;
            tokio::time::sleep_until(release.into()).await;
            if out_tx.send(dg).await.is_err() {
                break;
            }
        }
    }));
    JitterSim { rx: out_rx, _tasks: [reader, releaser] }
}

/// 模拟抖动的出口和它的两个后台任务（会话结束时一起取消，不再占着连接读数据报）。
struct JitterSim {
    rx: mpsc::Receiver<bytes::Bytes>,
    _tasks: [AbortOnDropHandle<()>; 2],
}

/// 收下一个数据报：开了模拟抖动时从模拟器里取。
async fn next_datagram(conn: &quinn::Connection, sim: &mut Option<JitterSim>) -> Option<bytes::Bytes> {
    match sim {
        Some(sim) => sim.rx.recv().await,
        None => conn.read_datagram().await.ok(),
    }
}

/// 键鼠发送队列最多攒这么多个事件（主机那边不读了时，控制端不能因此卡住）。
const INPUT_QUEUE_CAP: usize = 1024;

/// 主循环和键鼠发送任务之间的有界队列。主循环只往里放、从不等待；发送任务把攒下的一次写出去。
/// 连续的鼠标移动只留最后一个；满了先丢最早的鼠标移动，满队列无法容纳释放事件时清掉待发输入，优先释放所有键鼠。
#[derive(Debug, Default)]
struct InputQueue {
    events: VecDeque<InputEvent>,
    /// 已写进输入流的事件数
    sent: u64,
    /// 因为队列满被丢掉的事件数
    dropped: u64,
    /// 输入流写失败了（主机关掉了输入流）
    closed: bool,
}

impl InputQueue {
    fn push(&mut self, ev: InputEvent) {
        if matches!(ev, InputEvent::MouseMoveRel { dx: 0, dy: 0 }) {
            return;
        }
        if let InputEvent::MouseMoveRel { dx, dy } = ev
            && let Some(InputEvent::MouseMoveRel { dx: ldx, dy: ldy }) = self.events.back_mut()
        {
            *ldx = ldx.saturating_add(dx);
            *ldy = ldy.saturating_add(dy);
            // 来回抵消了就不用再发
            if (*ldx, *ldy) == (0, 0) {
                self.events.pop_back();
            }
            return;
        }
        if matches!(ev, InputEvent::MouseMove { .. })
            && let Some(last @ InputEvent::MouseMove { .. }) = self.events.back_mut()
        {
            *last = ev;
            return;
        }
        if self.events.len() >= INPUT_QUEUE_CAP {
            match self.events.iter().position(|e| matches!(e, InputEvent::MouseMove { .. } | InputEvent::MouseMoveRel { .. })) {
                Some(i) => {
                    self.events.remove(i);
                }
                None => {
                    if matches!(ev, InputEvent::ReleaseAll | InputEvent::Key { down: false, .. }
                        | InputEvent::MouseButton { down: false, .. }) {
                        self.dropped += self.events.len() as u64;
                        self.events.clear();
                        self.events.push_back(InputEvent::ReleaseAll);
                    } else {
                        self.dropped += 1;
                    }
                    return;
                }
            }
            self.dropped += 1;
        }
        self.events.push_back(ev);
    }

    fn take(&mut self) -> Vec<InputEvent> {
        self.events.drain(..).collect()
    }
}

/// 加锁；另一边 panic 过也照样用里面的数据（只是些计数和排队的事件）。
fn lock_queue(q: &Mutex<InputQueue>) -> MutexGuard<'_, InputQueue> {
    q.lock().unwrap_or_else(|e| e.into_inner())
}

/// 键鼠输入的发送端：写流在独立任务里做，对方不读、流量控制卡住时也不会冻住主循环
/// （以前在主循环里直接 `write_all().await`，一卡住画面、心跳、退出按钮全都不动）。
struct InputSender {
    queue: Arc<Mutex<InputQueue>>,
    notify: Arc<Notify>,
    _task: AbortOnDropHandle<()>,
}

impl InputSender {
    fn spawn(mut tx: quinn::SendStream) -> Self {
        let queue = Arc::new(Mutex::new(InputQueue::default()));
        let notify = Arc::new(Notify::new());
        let (q, n) = (queue.clone(), notify.clone());
        let task = tokio::spawn(async move {
            loop {
                n.notified().await;
                let batch = lock_queue(&q).take();
                if batch.is_empty() {
                    continue;
                }
                let mut buf = Vec::with_capacity(batch.len() * INPUT_EVENT_LEN);
                for ev in &batch {
                    buf.extend_from_slice(&ev.encode());
                }
                if tx.write_all(&buf).await.is_err() {
                    lock_queue(&q).closed = true;
                    break;
                }
                lock_queue(&q).sent += batch.len() as u64;
            }
        });
        Self { queue, notify, _task: AbortOnDropHandle::new(task) }
    }

    /// 放进发送队列；输入流已经关了时返回 false。
    fn send(&self, events: impl IntoIterator<Item = InputEvent>) -> bool {
        let mut q = lock_queue(&self.queue);
        if q.closed {
            return false;
        }
        for ev in events {
            q.push(ev);
        }
        drop(q);
        self.notify.notify_one();
        true
    }

    /// (已发送, 已丢弃)
    fn counts(&self) -> (u64, u64) {
        let q = lock_queue(&self.queue);
        (q.sent, q.dropped)
    }
}

/// 关键帧请求的节奏：冷却、画面没恢复时逐次加倍的退避，以及“请求之后迟迟没有新解码帧”的判断。
///
/// “恢复”指请求之后关键帧收齐、并且真的解码出了帧——只收齐不算：均衡、流畅模式下收齐的关键帧还要在
/// 播放缓冲里合法地等 20～150 ms，负的声音偏移还会把画面再推迟最多 200 ms，这期间没有新解码帧是正常的。
/// 以前收齐就把退避清零、判断“卡住”也不扣这段等待，于是每 150 ms 发一次不退避的请求。
#[derive(Debug)]
struct KeyframePacer {
    last_sent: Option<Instant>,
    backoff: u32,
    recovered: bool,
}

impl KeyframePacer {
    fn new() -> Self {
        Self { last_sent: None, backoff: 0, recovered: true }
    }

    /// 现在“卡住”多久才再要一次：150 ms、300 ms……最长 2.4 秒。
    fn stall_threshold(&self) -> Duration {
        KEYFRAME_STALL_THRESHOLD * (1u32 << self.backoff.min(4))
    }

    /// 每个节拍先调用：重组器不在等关键帧、且上次请求之后解码出过帧，才算恢复。
    fn observe(&mut self, awaiting_since: Option<Instant>, last_decoded: Option<Instant>) {
        if awaiting_since.is_none() && self.last_sent.is_none_or(|t| last_decoded.is_some_and(|d| d >= t)) {
            self.recovered = true;
        }
    }

    /// 离上次请求够久了没有（够久了才去取重组器的请求标记）。
    fn ready(&self, now: Instant) -> bool {
        let min_gap = if self.recovered { KEYFRAME_COOLDOWN } else { self.stall_threshold() };
        self.last_sent.is_none_or(|t| now.saturating_duration_since(t) >= min_gap)
    }

    /// 除了重组器自己要之外，画面是否卡住了需要再要一次。
    /// `hold` 是收齐的帧合法地还要等多久才解码（播放缓冲 + 负声音偏移推迟的画面）。
    fn stalled(&self, now: Instant, awaiting_since: Option<Instant>, last_decoded: Option<Instant>, hold: Duration) -> bool {
        let threshold = self.stall_threshold();
        // 一直在等关键帧（关键帧还没收齐）：和播放缓冲无关
        if let Some(since) = awaiting_since {
            let ref_t = self.last_sent.map_or(since, |t| t.max(since));
            if now.saturating_duration_since(ref_t) >= threshold {
                return true;
            }
        }
        // 请求之后一直没有新解码帧：扣掉播放缓冲里合法的等待再算
        self.last_sent.is_some_and(|last| {
            last_decoded.is_none_or(|d| d < last) && now.saturating_duration_since(last) >= threshold + hold
        })
    }

    /// 发出了一次请求：上次的请求没换来恢复就继续拉长间隔，恢复过就从头算。
    fn on_sent(&mut self, now: Instant) {
        self.backoff = if self.recovered { 0 } else { self.backoff.saturating_add(1) };
        self.recovered = false;
        self.last_sent = Some(now);
    }
}

/// 收齐的帧合法地还要等多久才解码：播放缓冲，加上负声音偏移推迟的画面（见 `VideoSink::set_audio_offset`）。
fn video_hold(playout_delay: Option<Duration>, audio_offset_ms: i32) -> Duration {
    let offset_hold = u64::try_from(audio_offset_ms.saturating_neg()).unwrap_or(0);
    playout_delay.unwrap_or_default() + Duration::from_millis(offset_hold)
}

/// 音频包往前跳这么多号以内算丢包；往回这么多号以内算乱序迟到，更远的当成序号重来。
const AUDIO_SEQ_WINDOW: u32 = 1000;

/// 按序号统计音频的收到 / 丢失，每个序号只算一次（主机丢包时会重复发）。序号环绕安全：只有往前跳号
/// 才计丢包，迟到的包或副本补上就扣回来，不把期望序号往回拨。
#[derive(Debug, Default)]
struct AudioLossCounter {
    next: Option<u32>,
    received: u64,
    lost: u64,
    /// 算成丢了、还可能补上的序号，最多记 [`AUDIO_SEQ_WINDOW`] 个
    missing: VecDeque<u32>,
}

impl AudioLossCounter {
    fn on_packet(&mut self, seq: u32) {
        if let Some(expected) = self.next {
            let ahead = seq.wrapping_sub(expected);
            if ahead < AUDIO_SEQ_WINDOW {
                self.lost += u64::from(ahead);
                self.missing.extend((0..ahead).map(|i| expected.wrapping_add(i)));
                let excess = self.missing.len().saturating_sub(AUDIO_SEQ_WINDOW as usize);
                self.missing.drain(..excess);
            } else if expected.wrapping_sub(seq) > AUDIO_SEQ_WINDOW {
                // 跳得太远（往前或往后）：不计丢包，从这里重新数
                self.missing.clear();
            } else {
                // 迟到的包补上缺口；不缺的就是副本
                if let Some(i) = self.missing.iter().position(|&m| m == seq) {
                    self.missing.remove(i);
                    self.lost -= 1;
                    self.received += 1;
                }
                return;
            }
        }
        self.received += 1;
        self.next = Some(seq.wrapping_add(1));
    }
}

/// 接收报告的统计窗口至少这么长才报：太短的窗口里几个包就能算出几百 Mbps（窗口最短按 1 ms 算），
/// 主机会拿它当线路容量。不够长就这次不报，计数留到下一次一起报。
/// （主机把 rx_kbps 当真实速率用，0 并不表示“没数据”，所以不能报 0。）
const MIN_REPORT_WINDOW: Duration = Duration::from_millis(200);

/// 这个窗口里的接收速率（kbps）；窗口太短返回 None（这次不报）。
fn report_rx_kbps(bytes: u64, window: Duration) -> Option<u32> {
    if window < MIN_REPORT_WINDOW {
        return None;
    }
    let ms = window.as_millis().max(1) as u64;
    Some((bytes.saturating_mul(8) / ms).min(u64::from(u32::MAX)) as u32)
}

/// 接收报告的计数：从上次报告到现在收到、丢了多少。
#[derive(Default)]
struct ReportWindow {
    /// 从收到第一个视频包算起：否则第一份报告把开流前的空等也算进去，
    /// 收到的速率被摊薄（实测 30 Mbps 的线路第一份报告只有 4 Mbps），主机就降得太狠、爬得很慢
    since: Option<Instant>,
    bytes: u64,
    base: (u64, u64),
}

impl ReportWindow {
    fn on_video(&mut self, now: Instant, bytes: usize) {
        self.since.get_or_insert(now);
        self.bytes += bytes as u64;
    }

    /// 生成报告并开始下一个窗口。窗口太短（比如第一个视频包刚到）返回 None，计数留到下次一起报。
    fn take(&mut self, reassembler: &mut FrameReassembler, now: Instant) -> Option<ControlMessage> {
        let rx_kbps = report_rx_kbps(self.bytes, now.saturating_duration_since(self.since?))?;
        let st = reassembler.stats(now);
        let received = st.packets_received.saturating_sub(self.base.0);
        // 迟到的包会把之前算的丢包扣回去，所以累计值可能变小
        let lost = st.packets_lost_raw.saturating_sub(self.base.1);
        *self = Self { since: Some(now), bytes: 0, base: (st.packets_received, st.packets_lost_raw) };
        stream_proto::courtesy::note_video_loss(received, lost);
        Some(ControlMessage::ReceiverReport {
            received: received.min(u64::from(u32::MAX)) as u32,
            lost: lost.min(u64::from(u32::MAX)) as u32,
            rx_kbps,
        })
    }
}

/// 固定内存的分布统计（算分位数用），代替每帧往无界 `Vec<f64>` 里追加：
/// 按微秒分桶，1024 µs 以下每微秒一桶，往上每个 2 倍区间分 512 桶（相对误差 < 0.2%），
/// 最大约 71 分钟，更大的算进最后一桶。负数按 0 算。一个约 96 KB，用到时才分配。
#[derive(Debug, Default)]
struct Histogram {
    counts: Vec<u64>,
    total: u64,
}

const HIST_LINEAR: u64 = 1024;
const HIST_SUB: u64 = 512;
const HIST_OCTAVES: u64 = 22;
const HIST_BUCKETS: usize = (HIST_LINEAR + HIST_OCTAVES * HIST_SUB) as usize;

impl Histogram {
    fn bucket(us: u64) -> usize {
        if us < HIST_LINEAR {
            return us as usize;
        }
        let us = us.min((HIST_LINEAR << HIST_OCTAVES) - 1);
        let shift = u64::from(63 - us.leading_zeros()) - 9;
        let mant = us >> shift;
        (HIST_LINEAR + (shift - 1) * HIST_SUB + (mant - HIST_SUB)) as usize
    }

    /// 桶的代表值（微秒）：桶的中点。
    fn bucket_value_us(idx: usize) -> u64 {
        let idx = idx as u64;
        if idx < HIST_LINEAR {
            return idx;
        }
        let k = idx - HIST_LINEAR;
        let shift = k / HIST_SUB + 1;
        let low = (HIST_SUB + k % HIST_SUB) << shift;
        low + (1u64 << shift) / 2
    }

    fn record(&mut self, ms: f64) {
        if !ms.is_finite() {
            return;
        }
        if self.counts.is_empty() {
            self.counts = vec![0; HIST_BUCKETS];
        }
        let us = (ms.max(0.0) * 1000.0).round() as u64;
        self.counts[Self::bucket(us)] += 1;
        self.total += 1;
    }

    /// 第 q 分位（取法和以前排序后取 `ceil(n·q)-1` 位一致），单位毫秒。
    fn percentile(&self, q: f64) -> Option<f64> {
        if self.total == 0 {
            return None;
        }
        let rank = ((self.total as f64 * q).ceil() as u64).saturating_sub(1).min(self.total - 1);
        let mut cum = 0u64;
        for (idx, &c) in self.counts.iter().enumerate() {
            cum += c;
            if cum > rank {
                return Some(Self::bucket_value_us(idx) as f64 / 1000.0);
            }
        }
        None
    }
}

/// 会话里各项延迟的分布（退出时算中位数、P95）。
#[derive(Debug, Default)]
struct LatencyStats {
    capture: Histogram,
    encode: Histogram,
    decode: Histogram,
    cap_to_dec: Histogram,
    present: Histogram,
    rtt: Histogram,
}

/// 没有键鼠来源时永远挂起，让 select! 的这个分支不触发。
/// Bounded event storage shared by both native presenters. A single wakeup
/// represents the whole batch, so the UI thread never blocks on a full pipe.
pub struct LocalInputSender {
    queue: Arc<Mutex<InputQueue>>,
    wake: mpsc::Sender<()>,
}

pub struct LocalInputReceiver {
    queue: Arc<Mutex<InputQueue>>,
    wake: mpsc::Receiver<()>,
}

pub fn input_channel() -> (LocalInputSender, LocalInputReceiver) {
    let (tx, rx) = mpsc::channel(1);
    let queue = Arc::new(Mutex::new(InputQueue::default()));
    (LocalInputSender { queue: queue.clone(), wake: tx }, LocalInputReceiver { queue, wake: rx })
}

impl LocalInputSender {
    /// 一次输入法提交整体入队，避免队列不足时只输入半个词或丢掉回车键的抬起。
    pub fn try_send_batch(&self, events: &[InputEvent]) -> bool {
        let mut queue = lock_queue(&self.queue);
        if self.wake.is_closed() || events.len() > INPUT_QUEUE_CAP - queue.events.len() {
            return false;
        }
        queue.events.extend(events);
        drop(queue);
        let _ = self.wake.try_send(());
        true
    }

    pub fn send(&self, event: InputEvent) {
        if self.wake.is_closed() { return; }
        lock_queue(&self.queue).push(event);
        let _ = self.wake.try_send(());
    }
}

impl LocalInputReceiver {
    pub async fn recv(&mut self) -> Option<Vec<InputEvent>> {
        loop {
            self.wake.recv().await?;
            let events = lock_queue(&self.queue).take();
            if !events.is_empty() { return Some(events); }
        }
    }
}

async fn recv_input(rx: &mut Option<LocalInputReceiver>) -> Option<Vec<InputEvent>> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// 接收报告的周期：每隔这么久告诉主机一次收到多少、丢了多少，主机据此调码率。
const RECEIVER_REPORT_INTERVAL: Duration = Duration::from_millis(500);

/// 发出切换编码器请求后，这么久之内收到的主机统计不用来更新菜单（可能是切换前发的）。
const ENCODER_SWITCH_SETTLE: Duration = Duration::from_secs(3);

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_f64(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        (z >> 11) as f64 / ((1u64 << 53) as f64)
    }

    fn should_drop(&mut self, loss: f64) -> bool {
        loss > 0.0 && self.next_f64() < loss
    }
}

/// `endpoint` 是 `conn` 所在的端点，模拟网络时用它认准是哪条线路。
pub async fn run_client_session(
    endpoint: &quinn::Endpoint,
    conn: quinn::Connection,
    sink: Box<dyn VideoSink>,
    opts: ClientOptions,
) -> Result<ClientSessionSummary> {
    let result = run_session(endpoint, conn.clone(), sink, opts).await;
    // 远端关闭可能先唤醒数据报读、控制流读或写。三条路径都要保留明确的恢复原因。
    if !result.as_ref().is_ok_and(|s| s.user_closed)
        && let Some(quinn::ConnectionError::ApplicationClosed(close)) = conn.close_reason()
        && let Some(failure) = stream_proto::VideoFailure::from_reason(&close.reason)
    {
        diag::warn!("client: remote video unavailable ({failure:?})");
        return Err(failure.into());
    }
    result
}

async fn run_session(
    endpoint: &quinn::Endpoint,
    conn: quinn::Connection,
    mut sink: Box<dyn VideoSink>,
    opts: ClientOptions,
) -> Result<ClientSessionSummary> {
    let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await.context("打开控制流失败")?;
    let client_caps = Capabilities {
        codecs: sink.supported_codecs(),
        clipboard: opts.allow_clipboard && sink.supports_clipboard(),
        cursor_position: sink.supports_cursor_position(),
        platform: std::env::consts::OS.into(),
        whole_frame_fec: true,
        ..opts.capabilities.clone()
    };
    write_control(
        &mut ctrl_tx,
        &ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: "client".into(),
            capabilities: client_caps.clone(),
            chain: opts.chain.clone(),
            allow_loop: opts.allow_loop,
        },
    )
    .await?;

    // QUIC 保活不代表主机能启动视频。等首条回复时也要能取消，且不能反复取消已读了一半的控制消息。
    let route_kind = RouteKind::from_ip(conn.remote_address().ip());
    let mut early_actions = VecDeque::new();
    let host_state = {
        let reply = tokio::time::timeout(Duration::from_secs(15), read_control(&mut ctrl_rx));
        tokio::pin!(reply);
        loop {
            tokio::select! {
                res = &mut reply => break res.context("已连接，但远程设备没有及时回复视频参数，请检查被控服务")??,
                _ = tokio::time::sleep(Duration::from_millis(80)) => {
                    while let Some(action) = sink.poll_ui_action() {
                        if action == UiAction::Quit {
                            let _ = ctrl_tx.finish();
                            sink.finish()?;
                            return Ok(ClientSessionSummary {
                                user_closed: true, route_kind, active_profile_label: opts.desired_profile.display_label(),
                                ..Default::default()
                            });
                        }
                        early_actions.push_back(action);
                    }
                }
            }
        }
    };
    let (monitors, mut active_monitor, mut active_profile, host_caps) = match host_state {
        ControlMessage::HostState {
            monitors,
            active_monitor,
            active_profile,
            capabilities,
        } => (monitors, active_monitor, active_profile, capabilities),
        ControlMessage::LoopDetected { path } => return Err(stream_proto::LoopDetected { path }.into()),
        other => anyhow::bail!("主机首条回复不是 HostState: {other:?}"),
    };

    if opts.desired_profile.is_valid() {
        active_profile = opts.desired_profile;
    }
    // 要记住的设置只跟着用户的操作走：编码器级别、自动降档临时改的不算
    let mut user_profile = active_profile;
    if opts.desired_monitor != -1 {
        active_monitor = requested_monitor(&monitors, opts.desired_monitor);
    }
    let mut follow_host = opts.follow_host_resolution;
    if follow_host {
        active_profile.height = follow_host_height(&monitors, active_monitor);
    }
    // 编码协商：用户指定的优先，否则局域网用 H.264、公网优先 HEVC
    let is_lan = route_kind == RouteKind::Lan;
    let available_codecs: Vec<Codec> = host_caps
        .codecs
        .iter()
        .copied()
        .filter(|c| client_caps.codecs.contains(c))
        .collect();
    let codec = choose_codec(&host_caps, &client_caps, is_lan, opts.preferred_codec)
        .context("主机和本机没有共同支持的视频编码")?;
    if let Some(wanted) = opts.preferred_codec
        && wanted != codec
    {
        diag::warn!("client: {wanted} not supported by both sides, using {codec}");
    }
    diag::log!(
        "client: video codec={codec} route={:?} host_codecs={} local_codecs={}",
        route_kind,
        codec_list(&host_caps.codecs),
        codec_list(&client_caps.codecs),
    );
    active_profile.codec = codec;

    // 开流前就换好编码器，免得先用默认的建一次管线
    let initial_encoder = opts.encoder.clone().filter(|id| {
        let known = host_caps.encoders.iter().any(|e| &e.id == id);
        if !known {
            diag::warn!("client: host has no encoder {id}, available: {:?}", host_caps.encoders.iter().map(|e| &e.id).collect::<Vec<_>>());
        }
        known
    });
    if let Some(id) = &initial_encoder {
        write_control(&mut ctrl_tx, &ControlMessage::SetEncoder { id: Some(id.clone()) }).await?;
    }
    // 延迟模式也在开流前告诉主机（流畅模式的编码器预设不一样，免得建两次管线）
    let mut playout = PlayoutClock::new(opts.latency_mode);
    if host_caps.latency_modes && opts.latency_mode != LatencyMode::LowLatency {
        write_control(&mut ctrl_tx, &ControlMessage::SetLatencyMode { mode: opts.latency_mode }).await?;
    }
    sink.set_playout_delay(playout.delay());
    diag::log!("client: latency mode {}", opts.latency_mode.key());
    let mut audio_offset_ms = crate::clamp_audio_offset(opts.audio_offset_ms);
    if audio_offset_ms != 0 {
        diag::log!("client: audio offset {audio_offset_ms:+} ms");
    }
    sink.set_audio_offset(audio_offset_ms);
    // 在开流前就告知主机初始控制状态。旧版依靠它避免第一条管线先画光标再关掉。
    // GUOSHUCHENG 的两次 DXGI / NVENC 设备挂起与切回内嵌光标时间吻合，具体触发点未确认。
    // 双方支持位置同步时，从建管线开始就不画光标，切到仅观看也不改变采集器属性。
    early_actions.extend(std::iter::from_fn(|| sink.poll_ui_action()));
    if early_actions.contains(&UiAction::Quit) {
        let _ = ctrl_tx.finish();
        sink.finish()?;
        return Ok(ClientSessionSummary {
            user_closed: true, route_kind, active_profile_label: active_profile.display_label(), ..Default::default()
        });
    }
    let initial_control = early_actions.iter().rev().find_map(|a| match a {
        UiAction::SetControl(on) => Some(*on),
        _ => None,
    });
    let cursor_position = client_caps.cursor_position && host_caps.cursor_position;
    let mut control_enabled = initial_control.unwrap_or(false);
    if initial_control.is_some() || cursor_position {
        write_control(&mut ctrl_tx, &control_message(control_enabled, cursor_position)).await?;
    }
    diag::log!("client: independent cursor position={cursor_position}");
    early_actions.retain(|a| !matches!(a, UiAction::SetControl(_)));
    let (clipboard_ctrl, _clipboard_task) = if client_caps.clipboard
        && host_caps.clipboard
        && let Some(clip_session) = sink.take_clipboard_session()
    {
        let (ctrl, task) = crate::clipboard::spawn_client_clipboard(
            conn.clone(),
            clip_session,
            control_enabled,
        );
        (Some(ctrl), Some(task))
    } else {
        (None, None)
    };
    write_control(
        &mut ctrl_tx,
        &ControlMessage::StartStream {
            profile: active_profile,
            monitor_index: active_monitor,
        },
    )
    .await?;

    // 键鼠输入：独立的可靠单向流，首字节标明类型
    sink.set_unicode_input_supported(host_caps.unicode_input);
    sink.set_relative_mouse_supported(host_caps.relative_mouse);
    let mut input_rx = sink.take_input_events();
    let mut input_tx = if input_rx.is_some() {
        let mut tx = conn.open_uni().await.context("打开键鼠输入流失败")?;
        tx.write_all(&[STREAM_TAG_INPUT]).await.context("写入键鼠输入流失败")?;
        Some(InputSender::spawn(tx))
    } else {
        None
    };
    // 输入流关掉之后，之前发送 / 丢弃的计数
    let mut input_counts_closed = (0u64, 0u64);

    let mut audio_enabled = opts.audio;
    if audio_enabled {
        write_control(&mut ctrl_tx, &ControlMessage::SetAudio { enabled: true }).await?;
    }
    let mut audio_loss = AudioLossCounter::default();

    // 独立控制流读任务（会话退出时取消）
    let (ctrl_in_tx, mut ctrl_in_rx) = mpsc::channel::<Result<ControlMessage>>(64);
    let _ctrl_reader = AbortOnDropHandle::new(tokio::spawn(async move {
        loop {
            let msg = read_control(&mut ctrl_rx).await;
            let is_err = msg.is_err();
            if ctrl_in_tx.send(msg).await.is_err() || is_err {
                break;
            }
        }
    }));

    let clock = MonotonicClock::new();
    let mut clock_sync = ClockSync::default();
    // 启动时连续发 3 次 ClockPing 加速初始时钟锁定
    for _ in 0..3 {
        let ping = clock_sync.ping(clock.now_us(), Instant::now());
        let _ = conn.send_datagram(ping.encode());
    }

    let initial_jitter = if active_profile.height >= 2160 {
        opts.jitter_ms.max(45)
    } else {
        opts.jitter_ms
    };
    let mut jitter_base_ms = initial_jitter;
    let mut reassembler = FrameReassembler::new(jitter_timeout(jitter_base_ms, &playout));
    // 上次告诉后端和重组器的缓冲（毫秒），变化够大才再告诉
    let mut applied_playout_ms = playout.delay().map_or(0.0, |d| d.as_secs_f64() * 1000.0);
    // 每秒日志里的显示间隔（毫秒）：看画面匀不匀
    let mut gap_samples: Vec<f64> = Vec::new();
    let mut prng = SplitMix64(0x2026_1204_cafe_babe);
    let mut network_sim = SimHandle::new(endpoint, conn.remote_address(), opts.network_sim);
    let mut jitter_sim = (opts.simulated_jitter_ms > 0).then(|| {
        diag::log!("client: simulated network jitter 0..{} ms", opts.simulated_jitter_ms);
        spawn_jitter_sim(conn.clone(), opts.simulated_jitter_ms)
    });
    // 接收报告：主机支持自动调码率时才发（旧版主机不认识这条消息，收到会断开）
    let send_reports = host_caps.rate_control;
    let mut report = ReportWindow::default();
    let mut tick_report = tokio::time::interval(RECEIVER_REPORT_INTERVAL);
    let mut encoder_kbps: Option<u32> = None;
    // 主机实际在用的编码器，和控制端选的那个（None 为自动）
    let mut host_encoder: Option<String> = None;
    let mut bandwidth_limited = false;
    let mut chosen_encoder: Option<String> = initial_encoder;
    // 最近一次发出切换编码器请求的时刻
    let mut encoder_switch_at: Option<Instant> = chosen_encoder.as_ref().map(|_| Instant::now());

    let mut hb_seq = 1u64;
    // 同一可靠控制流按序处理。收到切档后的首个心跳答复前，不接受旧档位覆盖。
    let mut profile_barrier = Some(hb_seq);
    let mut user_closed = false;
    let mut tick_10ms = tokio::time::interval(DECODE_TICK);
    let mut tick_500ms = tokio::time::interval(HEARTBEAT_INTERVAL);
    let mut host_recovering = false;
    let mut tick_hud = tokio::time::interval(HUD_INTERVAL);
    // 每秒写一行日志用的计数
    let mut stat_frames = 0u64;
    let mut stat_at = Instant::now();
    diag::log!("client: session start host={} profile=\"{}\"", conn.remote_address(), active_profile.log_label());

    let mut lat = LatencyStats::default();

    let mut latest_capture_ms: Option<f64> = None;
    let mut latest_encode_ms: Option<f64> = None;
    let mut latest_decode_ms: Option<f64> = None;
    let mut latest_cap_to_dec_ms: Option<f64> = None;
    let mut peak_cap_to_dec_ms: Option<f64> = None;
    let mut latest_present_ms: Option<f64> = None;

    let mut recent_bytes = 0usize;
    let mut bytes_window: VecDeque<(Instant, usize)> = VecDeque::new();
    let mut decoded_window: VecDeque<Instant> = VecDeque::new();
    let mut total_rx_bytes = 0u64;
    let session_start = Instant::now();
    let mut frames_decoded = 0u64;
    let mut last_decoded_at: Option<Instant> = None;
    let mut longest_decoded_gap = Duration::ZERO;
    let mut freeze_over_100ms = 0u64;

    let mut keyframe_requests_sent = 0u64;
    let mut kf_pacer = KeyframePacer::new();
    let mut fallback = ResolutionFallback::new();
    let mut auto_resolution = opts.auto_resolution;
    // 画面停了多久最早从这里算起：开始会话，或上一次重新开始画面
    let mut frozen_from = session_start;
    let mut loop_watch = LoopWatch::new("client", DECODE_TICK);
    let mut end_reason = "connection closed";
    // 上一次心跳时收到的视频字节数
    let mut heartbeat_rx_bytes = 0u64;
    let mut request_watermark: Option<u32> = None;
    let mut recovery_decode: Option<Instant> = None;
    let mut next_switch_idx = 0usize;
    let mut sorted_switches = opts.switch_schedule.clone();
    sorted_switches.sort_by_key(|(f, _)| *f);

    let mut monitors_list: Vec<MonitorInfo> = monitors;
    // 最近一次收到的远端光标形状：切屏后要按新显示器的尺寸重新缩放
    let mut remote_cursor: Option<CursorShape> = None;

    // Reuse one timer across incoming datagrams. Windows has its own pacing
    // thread and never arms this timer.
    let decode_timer = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(decode_timer);
    let mut armed_for = None;
    'session: loop {
        loop_watch.idle();
        let deadline = sink.next_decode_deadline();
        if deadline != armed_for {
            if let Some(at) = deadline {
                decode_timer.as_mut().reset(at.into());
            }
            armed_for = deadline;
        }
        tokio::select! {
            _ = &mut decode_timer, if armed_for.is_some() => {
                loop_watch.enter("decode deadline");
                armed_for = None;
                sink.submit_due_frames(Instant::now())?;
            }
            ctrl_msg = ctrl_in_rx.recv() => {
                loop_watch.enter("control message");
                match ctrl_msg {
                    Some(Ok(ControlMessage::HostStats { capture_us, encode_us, bitrate_kbps, profile, encoder, selected_encoder, bandwidth_limited: limited })) => {
                        host_encoder = encoder;
                        if limited != bandwidth_limited {
                            diag::log!("client: host says the link {} carry this profile", if limited { "cannot" } else { "can" });
                        }
                        bandwidth_limited = limited;
                        // 主机说现在选的是哪个（选的那个起不来时它会退回自动），菜单跟着它走。
                        // 刚发出切换请求的一小会儿里，收到的可能还是切换前的统计，不跟
                        if !host_caps.encoders.is_empty()
                            && encoder_switch_at.is_none_or(|t| t.elapsed() >= ENCODER_SWITCH_SETTLE)
                        {
                            if selected_encoder != chosen_encoder {
                                diag::log!("client: host reports encoder selection {}", selected_encoder.as_deref().unwrap_or("auto"));
                            }
                            chosen_encoder = selected_encoder;
                        }
                        encoder_kbps = Some(bitrate_kbps);
                        let cap_ms = f64::from(capture_us) / 1000.0;
                        let enc_ms = f64::from(encode_us) / 1000.0;
                        latest_capture_ms = Some(cap_ms);
                        latest_encode_ms = Some(enc_ms);
                        lat.capture.record(cap_ms);
                        lat.encode.record(enc_ms);
                        if profile_barrier.is_none() && profile.is_valid() {
                            active_profile = profile;
                        }
                        jitter_base_ms = if active_profile.height >= 2160 { opts.jitter_ms.max(45) } else { opts.jitter_ms };
                        reassembler.set_jitter_timeout(jitter_timeout(jitter_base_ms, &playout));
                        let healthy = reassembler.awaiting_keyframe_since().is_none();
                        if profile_barrier.is_none()
                            && let Some(profile) = fallback.on_stats(bitrate_kbps, limited, healthy, active_profile, Instant::now())
                        {
                            diag::log!("client: link has room again, raising to {}p", profile.height);
                            active_profile = profile;
                            let _ = send_profile(&mut ctrl_tx, &mut profile_barrier, hb_seq, profile).await;
                        }
                    }
                    Some(Ok(ControlMessage::HeartbeatAck { seq, video_recovering })) => {
                        host_recovering = video_recovering;
                        if profile_barrier.is_some_and(|barrier| seq >= barrier) {
                            profile_barrier = None;
                        }
                    }
                    // 主机在显示器插拔后推送最新列表，刷新菜单
                    Some(Ok(ControlMessage::HostState { monitors, active_monitor: am, .. })) => {
                        monitors_list = monitors;
                        active_monitor = am;
                        if cursor_position {
                            sink.set_remote_cursor_position(None);
                        }
                        if follow_host {
                            let height = follow_host_height(&monitors_list, active_monitor);
                            restart_fallback(&mut fallback, &mut reassembler, &mut frozen_from);
                            if height != active_profile.height {
                                active_profile.height = height;
                                send_profile(&mut ctrl_tx, &mut profile_barrier, hb_seq, active_profile).await?;
                            }
                        } else {
                            forget_failures(&mut fallback, &mut reassembler, &mut frozen_from);
                        }
                        if let Some(shape) = &remote_cursor {
                            sink.set_remote_cursor(shape, source_width_px(&monitors_list, active_monitor));
                        }
                    }
                    Some(Ok(ControlMessage::CursorShape { width, height, hot_x, hot_y, scale_percent, rgba_base64, system })) => {
                        match CursorShape::from_message_fields(width, height, hot_x, hot_y, scale_percent, &rgba_base64) {
                            Ok(mut shape) => {
                                shape.system = system;
                                sink.set_remote_cursor(&shape, source_width_px(&monitors_list, active_monitor));
                                remote_cursor = Some(shape);
                            }
                            Err(err) => diag::warn!("client: ignoring invalid cursor shape: {err:#}"),
                        }
                    }
                    Some(Ok(ControlMessage::CursorVisible { visible })) => {
                        sink.set_remote_cursor_visible(visible);
                    }
                    Some(Ok(ControlMessage::CursorPosition { monitor_index, position }))
                        if cursor_position && !control_enabled && monitor_index == active_monitor => {
                        let point = position.and_then(|(x, y)| {
                            let m = source_monitor(&monitors_list, active_monitor)?;
                            (x < m.width && y < m.height).then_some(RemoteCursorPosition {
                                x, y, source_width: m.width, source_height: m.height,
                            })
                        });
                        sink.set_remote_cursor_position(point);
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        end_reason = "control stream closed";
                        break;
                    }
                }
            }

            ev = recv_input(&mut input_rx) => {
                loop_watch.enter("input");
                let Some(batch) = ev else {
                    input_rx = None;
                    continue;
                };
                if let Some(tx) = input_tx.as_ref()
                    && !tx.send(batch.into_iter().filter(|ev| {
                        (host_caps.unicode_input || !matches!(ev, InputEvent::Text(_)))
                            && (host_caps.relative_mouse || !matches!(ev, InputEvent::MouseMoveRel { .. }))
                    }))
                {
                    diag::warn!("client: input stream closed, stopped sending input");
                    input_counts_closed = tx.counts();
                    input_tx = None;
                    input_rx = None;
                }
            }

            dg = next_datagram(&conn, &mut jitter_sim) => {
                loop_watch.enter("network packet");
                let Some(bytes) = dg else { break };
                let now = Instant::now();
                let pkt_len = bytes.len();
                let Ok(msg) = Datagram::decode_bytes(bytes) else { continue };
                match msg {
                    Datagram::ClockPong(pong) => {
                        if let Some(rtt) = clock_sync.on_pong(pong, clock.now_us(), now) {
                            lat.rtt.record(rtt);
                            reassembler.set_rtt(Duration::from_secs_f64(rtt / 1000.0));
                            playout.on_rtt(rtt);
                        }
                    }
                    Datagram::VideoShard(shard) => {
                        if prng.should_drop(opts.simulated_loss) {
                            continue;
                        }
                        total_rx_bytes += pkt_len as u64;
                        report.on_video(now, pkt_len);
                        recent_bytes += pkt_len;
                        bytes_window.push_back((now, pkt_len));
                        let (frames, nacks) = reassembler.push_shard(shard, now);
                        for nack in nacks {
                            let _ = conn.send_datagram(nack.encode());
                        }
                        deliver(sink.as_mut(), &mut playout, &clock_sync, &clock, active_profile.height, frames)?;
                    }
                    Datagram::VideoFec(fec) => {
                        if prng.should_drop(opts.simulated_loss) {
                            continue;
                        }
                        total_rx_bytes += pkt_len as u64;
                        report.on_video(now, pkt_len);
                        recent_bytes += pkt_len;
                        bytes_window.push_back((now, pkt_len));
                        let (frames, nacks) = reassembler.push_fec(fec, now);
                        for nack in nacks {
                            let _ = conn.send_datagram(nack.encode());
                        }
                        deliver(sink.as_mut(), &mut playout, &clock_sync, &clock, active_profile.height, frames)?;
                    }
                    Datagram::Audio(pkt) => {
                        // 只统计向前的跳号；乱序晚到的包照样交给后端，由它决定播不播
                        audio_loss.on_packet(pkt.seq);
                        sink.push_audio(pkt.seq, &pkt.payload);
                    }
                    _ => {}
                }
            }

            _ = tick_10ms.tick() => {
                loop_watch.tick();
                loop_watch.enter("decode and window events");
                sink.poll_audio();
                let now = Instant::now();
                let (frames, nacks) = reassembler.tick(now);
                for nack in nacks {
                    let _ = conn.send_datagram(nack.encode());
                }
                deliver(sink.as_mut(), &mut playout, &clock_sync, &clock, active_profile.height, frames)?;

                // 拉取已完成解码的样本
                let now = Instant::now();
                let client_now_us = clock.now_us();
                for ds in sink.drain_decode_samples() {
                    // 心跳可能比修复后的第一帧早到。实际出帧后不要再用旧通知覆盖画面。
                    host_recovering = false;
                    if let Some(prev) = last_decoded_at {
                        let gap = ds.decoded_at.saturating_duration_since(prev);
                        // 只在写日志时攒（每秒清一次），不写日志时不攒
                        if diag::enabled() {
                            gap_samples.push(gap.as_secs_f64() * 1000.0);
                        }
                        if gap > longest_decoded_gap {
                            longest_decoded_gap = gap;
                        }
                        if gap > Duration::from_millis(100) {
                            freeze_over_100ms += 1;
                        }
                    }
                    if request_watermark.is_none_or(|id| (ds.frame_id.wrapping_sub(id) as i32) > 0) {
                        recovery_decode = Some(ds.decoded_at);
                    }
                    last_decoded_at = Some(ds.decoded_at);
                    decoded_window.push_back(ds.decoded_at);
                    frames_decoded += 1;
                    latest_decode_ms = Some(ds.decode_ms);
                    lat.decode.record(ds.decode_ms);

                    let decoded_client_us = client_now_us
                        .saturating_sub(now.saturating_duration_since(ds.decoded_at).as_micros() as u64);
                    if let Some(c2d) =
                        clock_sync.elapsed_since_host_capture_ms(ds.capture_ts_us, decoded_client_us)
                    {
                        latest_cap_to_dec_ms = Some(c2d);
                        peak_cap_to_dec_ms = Some(peak_cap_to_dec_ms.map_or(c2d, |prev| prev.max(c2d)));
                        lat.cap_to_dec.record(c2d);
                    }
                }

                for ps in sink.drain_present_samples() {
                    if ps.presented_ns >= ps.decode_done_ns {
                        let ms = (ps.presented_ns - ps.decode_done_ns) as f64 / 1_000_000.0;
                        latest_present_ms = Some(ms);
                        lat.present.record(ms);
                    }
                }

                if sink.take_keyframe_request() {
                    diag::log!("client: decoder requested resync decoded={frames_decoded}");
                    reassembler.force_resync(now);
                }
                // 播放缓冲跟着线路抖动变了：补发等待和声音缓冲跟着变
                let playout_ms = playout.delay().map_or(0.0, |d| d.as_secs_f64() * 1000.0);
                if (playout_ms - applied_playout_ms).abs() >= 10.0 {
                    applied_playout_ms = playout_ms;
                    reassembler.set_jitter_timeout(jitter_timeout(jitter_base_ms, &playout));
                    sink.set_playout_delay(playout.delay());
                }
                // 丢帧触发关键帧请求；等关键帧（或请求后仍无新解码帧）超过 150ms 则重发。
                // 冷却只在这里做一次：冷却期内不取标记，标记留到冷却结束再发。
                // 上一次请求的关键帧还没完整收到之前，再请求的间隔逐次加倍（150 ms、300 ms……最长 2.4 秒）。
                // 每次请求主机都会发一个很大的关键帧。公网实测（4K）：一次小丢包之后按固定 100 ms 连发请求，
                // 主机每秒发十几个关键帧、码率冲到 60 Mbps，把线路挤到丢包 50%，关键帧更到不了，
                // 画面卡了 10 秒。所以关键帧没到时必须等，不能因为又丢了帧就马上再要。
                // 均衡、流畅模式（和负的声音偏移）下收齐的关键帧还要合法地等一会儿才解码，
                // 判断“卡住”时扣掉这段等待，退避也要等真正解码出帧才清零（见 KeyframePacer）。
                kf_pacer.observe(reassembler.awaiting_keyframe_since(), recovery_decode);
                // 已经有一个关键帧在路上（收到了一部分，正在补缺的分片）时不再要新的
                if !reassembler.keyframe_in_progress(now) && kf_pacer.ready(now) {
                    let resync = reassembler.take_keyframe_request();
                    let hold = video_hold(playout.delay(), audio_offset_ms);
                    let stalled = kf_pacer.stalled(now, reassembler.awaiting_keyframe_since(), recovery_decode, hold);
                    if resync || stalled {
                        kf_pacer.on_sent(now);
                        request_watermark = reassembler.frame_watermark();
                        recovery_decode = None;
                        keyframe_requests_sent += 1;
                        diag::log!("client: requesting keyframe kf_req={keyframe_requests_sent} decoded={frames_decoded} resync={resync} stalled={stalled}");
                        // 先报丢包再要关键帧：主机先把码率降下来，恢复帧才不会还按旧码率编得很大
                        if send_reports && let Some(msg) = report.take(&mut reassembler, now) {
                            let _ = write_control(&mut ctrl_tx, &msg).await;
                        }
                        // 一帧都没解出来过时，从开始等画面算起
                        let frozen = now.saturating_duration_since(last_decoded_at.map_or(frozen_from, |t| t.max(frozen_from)));
                        if auto_resolution
                            && let Some(profile) = fallback.keyframe_failed(
                                reassembler.failed_keyframes(), frozen, encoder_kbps, active_profile, now,
                            )
                        {
                            diag::log!("client: keyframes keep failing on this link, lowering to {}p", profile.height);
                            reassembler.forget_failed_keyframes();
                            active_profile = profile;
                            // 换分辨率自带一张关键帧
                            let _ = send_profile(&mut ctrl_tx, &mut profile_barrier, hb_seq, profile).await;
                        } else {
                            let _ = write_control(&mut ctrl_tx, &ControlMessage::RequestKeyframe).await;
                        }
                    }
                }

                // 自动化切换档位计划（用于 bench --switch-test）
                while let Some((trigger_frame, next_prof)) = sorted_switches.get(next_switch_idx).copied() {
                    if frames_decoded >= trigger_frame {
                        next_switch_idx += 1;
                        active_profile = next_prof;
                        let _ = send_profile(&mut ctrl_tx, &mut profile_barrier, hb_seq, next_prof).await;
                    } else {
                        break;
                    }
                }

                // 轮询控制端界面动作
                while let Some(action) = early_actions.pop_front().or_else(|| sink.poll_ui_action()) {
                    match action {
                        UiAction::ChangeProfile(change) => {
                            // 菜单是前一次 HUD 的快照：只改用户点的那一项。只有 SetCodec 才允许切编码。
                            let profile = VideoProfile {
                                height: change.height.unwrap_or(active_profile.height),
                                fps: change.fps.unwrap_or(active_profile.fps),
                                quality: change.quality.unwrap_or(active_profile.quality),
                                codec: active_profile.codec,
                            };
                            if !profile.is_valid() {
                                continue;
                            }
                            user_profile.quality = profile.quality;
                            if change.fps.is_some() {
                                user_profile.fps = profile.fps;
                            }
                            if let Some(height) = change.height {
                                user_profile.height = height;
                            }
                            // 选的正好是临时降到的那一档也算：之后不再自动升回去
                            let picked_height = change.height.is_some();
                            if picked_height {
                                follow_host = false;
                                restart_fallback(&mut fallback, &mut reassembler, &mut frozen_from);
                            }
                            let changed = profile != active_profile;
                            if changed {
                                forget_failures(&mut fallback, &mut reassembler, &mut frozen_from);
                                active_profile = profile;
                                let _ = send_profile(&mut ctrl_tx, &mut profile_barrier, hb_seq, profile).await;
                            }
                            if changed || picked_height {
                                notify_user_settings(&opts, follow_host, auto_resolution, user_profile, audio_offset_ms);
                            }
                        }
                        UiAction::SetCodec(codec) => {
                            if available_codecs.contains(&codec) && active_profile.codec != codec {
                                forget_failures(&mut fallback, &mut reassembler, &mut frozen_from);
                                active_profile.codec = codec;
                                let _ = send_profile(&mut ctrl_tx, &mut profile_barrier, hb_seq, active_profile).await;
                            }
                        }
                        UiAction::SetFollowHostResolution(enable) => {
                            follow_host = enable;
                            // 关掉跟随时，留在现在这一档
                            if !enable {
                                user_profile.height = fallback.wanted(active_profile).height;
                            }
                            notify_user_settings(&opts, follow_host, auto_resolution, user_profile, audio_offset_ms);
                            if follow_host {
                                restart_fallback(&mut fallback, &mut reassembler, &mut frozen_from);
                                let target_h = follow_host_height(&monitors_list, active_monitor);
                                if active_profile.height != target_h {
                                    active_profile.height = target_h;
                                    let _ = send_profile(&mut ctrl_tx, &mut profile_barrier, hb_seq, active_profile).await;
                                }
                            }
                        }
                        UiAction::SetAutoResolution(enable) => {
                            auto_resolution = enable;
                            let wanted = fallback.wanted(active_profile);
                            if !enable && wanted != active_profile {
                                diag::log!("client: automatic resolution turned off, back to {}p", wanted.height);
                                restart_fallback(&mut fallback, &mut reassembler, &mut frozen_from);
                                active_profile = wanted;
                                let _ = send_profile(&mut ctrl_tx, &mut profile_barrier, hb_seq, wanted).await;
                            }
                            notify_user_settings(&opts, follow_host, auto_resolution, user_profile, audio_offset_ms);
                        }
                        UiAction::SetMonitor(monitor_index) => {
                            let monitor_index = requested_monitor(&monitors_list, monitor_index);
                            if monitor_index != active_monitor {
                                active_monitor = monitor_index;
                                if follow_host {
                                    restart_fallback(&mut fallback, &mut reassembler, &mut frozen_from);
                                } else {
                                    forget_failures(&mut fallback, &mut reassembler, &mut frozen_from);
                                }
                                if cursor_position {
                                    sink.set_remote_cursor_position(None);
                                }
                                let _ = write_control(&mut ctrl_tx, &ControlMessage::SetMonitor { monitor_index }).await;
                                if follow_host {
                                    let target_h = follow_host_height(&monitors_list, active_monitor);
                                    if active_profile.height != target_h {
                                        active_profile.height = target_h;
                                        let _ = send_profile(&mut ctrl_tx, &mut profile_barrier, hb_seq, active_profile).await;
                                    }
                                }
                                if let Some(shape) = &remote_cursor {
                                    sink.set_remote_cursor(shape, source_width_px(&monitors_list, active_monitor));
                                }
                            }
                        }
                        UiAction::SetControl(on) => {
                            control_enabled = on;
                            if cursor_position {
                                sink.set_remote_cursor_position(None);
                            }
                            let _ = write_control(&mut ctrl_tx, &control_message(on, cursor_position)).await;
                            if let Some(ctrl) = clipboard_ctrl.as_ref() {
                                ctrl.set_control(on);
                            }
                        }
                        UiAction::RevokeClipboard => {
                            if let Some(ctrl) = clipboard_ctrl.as_ref() {
                                ctrl.revoke();
                            }
                        }
                        UiAction::SetLatencyMode(mode) => {
                            if mode != playout.mode() {
                                diag::log!("client: latency mode {}", mode.key());
                                // 只有进出流畅模式时主机才重建编码器，其他切换画面照旧
                                if host_caps.latency_modes && (mode == LatencyMode::Smooth || playout.mode() == LatencyMode::Smooth) {
                                    forget_failures(&mut fallback, &mut reassembler, &mut frozen_from);
                                }
                                playout.set_mode(mode);
                                applied_playout_ms = playout.delay().map_or(0.0, |d| d.as_secs_f64() * 1000.0);
                                reassembler.set_jitter_timeout(jitter_timeout(jitter_base_ms, &playout));
                                sink.set_playout_delay(playout.delay());
                                if host_caps.latency_modes {
                                    let _ = write_control(&mut ctrl_tx, &ControlMessage::SetLatencyMode { mode }).await;
                                }
                            }
                        }
                        UiAction::SetAudioOffset(ms) => {
                            let ms = crate::clamp_audio_offset(ms);
                            if ms != audio_offset_ms {
                                diag::log!("client: audio offset {ms:+} ms");
                                audio_offset_ms = ms;
                                sink.set_audio_offset(ms);
                                notify_user_settings(&opts, follow_host, auto_resolution, user_profile, audio_offset_ms);
                            }
                        }
                        UiAction::SetEncoder(id) => {
                            if !host_caps.encoders.is_empty() && id != chosen_encoder {
                                diag::log!("client: asking host for encoder {}", id.as_deref().unwrap_or("auto"));
                                forget_failures(&mut fallback, &mut reassembler, &mut frozen_from);
                                chosen_encoder = id.clone();
                                // 等主机报告新管线用的是哪个
                                host_encoder = None;
                                encoder_switch_at = Some(Instant::now());
                                let _ = write_control(&mut ctrl_tx, &ControlMessage::SetEncoder { id }).await;
                            }
                        }
                        UiAction::SetBandwidthLimit(limit_kbps) => {
                            network_sim.set(NetworkSim { limit_kbps, ..network_sim.current() });
                        }
                        UiAction::SetNetworkSim(sim) => {
                            diag::log!("client: simulated network {sim:?}");
                            network_sim.set(sim);
                        }
                        UiAction::SetAudio(enabled) => {
                            if audio_enabled != enabled {
                                audio_enabled = enabled;
                                let _ = write_control(&mut ctrl_tx, &ControlMessage::SetAudio { enabled }).await;
                            }
                        }
                        UiAction::Quit => {
                            user_closed = true;
                            end_reason = "closed by user";
                            break 'session;
                        }
                    }
                }

                if let Some(limit) = opts.max_frames
                    && frames_decoded >= limit
                {
                    end_reason = "frame limit reached";
                    break;
                }
            }

            _ = tick_report.tick(), if send_reports => {
                loop_watch.enter("receiver report");
                if let Some(msg) = report.take(&mut reassembler, Instant::now()) {
                    let _ = write_control(&mut ctrl_tx, &msg).await;
                }
            }

            _ = tick_500ms.tick() => {
                loop_watch.enter("heartbeat");
                let now = Instant::now();
                let packets = reassembler.stats(now);
                playout.on_packets(now, packets.packets_received, packets.packets_lost_raw);
                network_sim.follow(conn.remote_address());
                // 数据一直在来，却凑不齐一张能解码的画面：是线路的问题，继续等，不结束会话
                let receiving = total_rx_bytes != std::mem::replace(&mut heartbeat_rx_bytes, total_rx_bytes);
                if receiving && reassembler.awaiting_keyframe_since().is_some_and(|t| t.elapsed() >= Duration::from_secs(1)) {
                    sink.network_starved();
                }
                sink.check_video_health(host_recovering)
                    .inspect_err(|err| diag::warn!("client: ending session, video output failed: {err:#}"))?;
                let _ = write_control(&mut ctrl_tx, &ControlMessage::Heartbeat { seq: hb_seq }).await;
                hb_seq += 1;
                // 对时探测与心跳同一节拍（每 500ms），不再额外判断间隔，避免定时器抖动跳过一次
                let ping = clock_sync.ping(clock.now_us(), Instant::now());
                let _ = conn.send_datagram(ping.encode());
            }

            _ = tick_hud.tick() => {
                loop_watch.enter("HUD update");
                let now = Instant::now();
                while let Some(&(t, bytes)) = bytes_window.front() {
                    if now.saturating_duration_since(t) > Duration::from_secs(1) {
                        recent_bytes -= bytes;
                        bytes_window.pop_front();
                    } else {
                        break;
                    }
                }
                while let Some(&t) = decoded_window.front() {
                    if now.saturating_duration_since(t) > Duration::from_secs(1) {
                        decoded_window.pop_front();
                    } else {
                        break;
                    }
                }
                let fps = decoded_window.len() as f64;
                let rx_mbps = (recent_bytes as f64 * 8.0) / 1_000_000.0;
                let loss = reassembler.stats(now);
                let hud = HudSnapshot {
                    capture_ms: latest_capture_ms,
                    encode_ms: latest_encode_ms,
                    rtt_ms: clock_sync.latest_rtt_ms(),
                    decode_ms: latest_decode_ms,
                    capture_to_decode_ms: latest_cap_to_dec_ms,
                    decode_to_present_ms: latest_present_ms,
                    show_present_row: opts.show_present_row,
                    rx_mbps,
                    fps,
                    net_loss_pct: loss.net_loss_pct,
                    final_loss_pct: loss.final_loss_pct,
                    rtt_history: clock_sync.rtt_history(),
                    profile_label: active_profile.display_label(),
                    active_profile,
                    monitors: monitors_list.clone(),
                    active_monitor,
                    route_kind,
                    audio_enabled,
                    available_codecs: available_codecs.clone(),
                    elapsed_secs: session_start.elapsed().as_secs(),
                    follow_host_resolution: follow_host,
                    auto_resolution,
                    encoder_kbps,
                    network_sim: network_sim.current(),
                    host_encoders: host_caps.encoders.clone(),
                    chosen_encoder: chosen_encoder.clone(),
                    host_encoder: host_encoder.clone(),
                    bandwidth_limited,
                    latency_mode: playout.mode(),
                    playout_ms: playout.delay().map(|d| d.as_secs_f64() * 1000.0),
                    audio_offset_ms,
                };
                sink.update_hud(&hud);
                if diag::enabled() && stat_at.elapsed() >= Duration::from_secs(1) {
                    let secs = stat_at.elapsed().as_secs_f64();
                    let ms = |v: Option<f64>| v.map_or("-".to_string(), |v| format!("{v:.1}"));
                    let path = conn.stats().path;
                    // 显示间隔的波动，和比 1.5 帧还长的间隔个数：画面匀不匀
                    let period_ms = 1000.0 / f64::from(active_profile.fps.max(1));
                    let n = gap_samples.len().max(1) as f64;
                    let mean = gap_samples.iter().sum::<f64>() / n;
                    let gap_sd = (gap_samples.iter().map(|g| (g - mean).powi(2)).sum::<f64>() / n).sqrt();
                    let uneven = gap_samples.iter().filter(|&&g| g > period_ms * 1.5).count();
                    let gap_max = gap_samples.iter().copied().fold(0.0, f64::max);
                    gap_samples.clear();
                    diag::log!(
                        "client: stats decode_fps={:.0} cap_to_dec_ms={} decode_ms={} host_cap_ms={} enc_ms={} rtt_ms={} rx_mbps={rx_mbps:.2} enc_kbps={} net_loss={}% final_loss={}% wasted_rtx={} kf_req={keyframe_requests_sent} stalls_100ms={freeze_over_100ms} self_stalls={} audio_rx={} audio_lost={} link_rtt_ms={:.1} link_lost={}/{} mode={} buffer_ms={} gap_sd_ms={:.1} uneven={} gap_max_ms={gap_max:.1} peak_cap_to_dec_ms={} video_lost={}/{} frames_dropped={}{}",
                        (frames_decoded - stat_frames) as f64 / secs,
                        ms(hud.capture_to_decode_ms),
                        ms(hud.decode_ms),
                        ms(hud.capture_ms),
                        ms(hud.encode_ms),
                        ms(hud.rtt_ms),
                        encoder_kbps.map_or("-".to_string(), |k| k.to_string()),
                        ms(hud.net_loss_pct),
                        ms(hud.final_loss_pct),
                        loss.packets_rtx_unneeded,
                        loss.self_stalls,
                        audio_loss.received,
                        audio_loss.lost,
                        path.rtt.as_secs_f64() * 1000.0,
                        path.lost_packets,
                        path.sent_packets,
                        playout.mode().key(),
                        hud.playout_ms.map_or("-".to_string(), |v| format!("{v:.0}")),
                        gap_sd,
                        uneven,
                        ms(peak_cap_to_dec_ms.take()),
                        loss.packets_lost_raw,
                        loss.packets_received + loss.packets_lost_raw,
                        loss.frames_dropped,
                        if network_sim.current().is_off() {
                            String::new()
                        } else {
                            let sim = network_sim.current();
                            format!(" sim_delay_ms={} sim_loss={} sim_limit_kbps={} sim_dropped={}",
                                sim.delay_ms, netsim::loss_label(sim.loss_permille), sim.limit_kbps.unwrap_or(0), network_sim.dropped())
                        },
                    );
                    stat_frames = frames_decoded;
                    stat_at = Instant::now();
                }
            }
        }
    }

    match conn.close_reason() {
        Some(close) => diag::log!("client: session loop ended: {end_reason} ({close})"),
        None => diag::log!("client: session loop ended: {end_reason}"),
    }

    // End ownership before waiting for decoder/window teardown. StopStream alone
    // is a reversible pause. FIN tells the host no more commands will follow.
    let _ = tokio::time::timeout(
        HEARTBEAT_INTERVAL, write_control(&mut ctrl_tx, &ControlMessage::StopStream),
    ).await;
    let _ = ctrl_tx.finish();
    sink.finish()?;

    let exit_now = Instant::now();
    let client_now_us = clock.now_us();
    for ds in sink.drain_decode_samples() {
        if let Some(prev) = last_decoded_at {
            let gap = ds.decoded_at.saturating_duration_since(prev);
            if gap > longest_decoded_gap {
                longest_decoded_gap = gap;
            }
            if gap > Duration::from_millis(100) {
                freeze_over_100ms += 1;
            }
        }
        last_decoded_at = Some(ds.decoded_at);
        frames_decoded += 1;
        lat.decode.record(ds.decode_ms);
        let decoded_client_us = client_now_us
            .saturating_sub(exit_now.saturating_duration_since(ds.decoded_at).as_micros() as u64);
        if let Some(c2d) =
            clock_sync.elapsed_since_host_capture_ms(ds.capture_ts_us, decoded_client_us)
        {
            lat.cap_to_dec.record(c2d);
        }
    }
    for ps in sink.drain_present_samples() {
        if ps.presented_ns >= ps.decode_done_ns {
            lat.present.record((ps.presented_ns - ps.decode_done_ns) as f64 / 1_000_000.0);
        }
    }

    let input_counts = input_tx.as_ref().map_or(input_counts_closed, InputSender::counts);
    if input_counts.1 > 0 {
        diag::warn!("client: dropped {} input events because the host was not reading them", input_counts.1);
    }
    let mut summary = finalize_summary(
        &mut reassembler,
        Instant::now(),
        total_rx_bytes,
        session_start.elapsed(),
        frames_decoded,
        &lat,
        longest_decoded_gap,
        freeze_over_100ms,
        keyframe_requests_sent,
        input_counts,
        (audio_loss.received, audio_loss.lost),
        route_kind,
        fallback.wanted(active_profile).display_label(),
        user_closed,
    );
    summary.loop_blocked = loop_watch.blocked;
    summary.loop_unscheduled = loop_watch.unscheduled;
    // 主机带着“主动结束”的理由关掉连接：告诉上层别自动重连
    if let Some(quinn::ConnectionError::ApplicationClosed(close)) = conn.close_reason()
        && stream_proto::host_ended_on_purpose(&close.reason)
    {
        diag::log!("client: host ended the session ({})", String::from_utf8_lossy(&close.reason));
        summary.host_ended = true;
    }
    Ok(summary)
}

#[allow(clippy::too_many_arguments)]
fn finalize_summary(
    reassembler: &mut FrameReassembler,
    now: Instant,
    total_rx_bytes: u64,
    elapsed: Duration,
    frames_decoded: u64,
    lat: &LatencyStats,
    longest_decoded_gap: Duration,
    freeze_over_100ms_count: u64,
    keyframe_requests_sent: u64,
    // (已发送, 已丢弃)
    input_counts: (u64, u64),
    audio_stats: (u64, u64),
    route_kind: RouteKind,
    active_profile_label: String,
    user_closed: bool,
) -> ClientSessionSummary {
    let loss = reassembler.stats(now);
    let secs = elapsed.as_secs_f64().max(0.001);
    let rx_mbps = (total_rx_bytes as f64 * 8.0) / (secs * 1_000_000.0);
    let net_loss_pct = if loss.packets_received + loss.packets_lost_raw > 0 {
        Some(
            (loss.packets_lost_raw as f64 / (loss.packets_received + loss.packets_lost_raw) as f64)
                * 100.0,
        )
    } else {
        None
    };

    ClientSessionSummary {
        frames_delivered: loss.frames_delivered,
        frames_decoded,
        frames_dropped: loss.frames_dropped,
        frames_skipped: loss.frames_skipped,
        packets_received: loss.packets_received,
        packets_lost_raw: loss.packets_lost_raw,
        packets_recovered_fec: loss.packets_recovered_fec,
        packets_recovered_rtx: loss.packets_recovered_rtx,
        net_loss_pct,
        final_loss_pct: loss.final_loss_pct,
        rx_mbps,
        capture_ms_median: lat.capture.percentile(0.50),
        encode_ms_median: lat.encode.percentile(0.50),
        decode_ms_median: lat.decode.percentile(0.50),
        decode_ms_p95: lat.decode.percentile(0.95),
        capture_to_decode_ms_median: lat.cap_to_dec.percentile(0.50),
        capture_to_decode_ms_p95: lat.cap_to_dec.percentile(0.95),
        rtt_ms_median: lat.rtt.percentile(0.50),
        decode_to_present_ms_median: lat.present.percentile(0.50),
        longest_decoded_gap_ms: longest_decoded_gap.as_secs_f64() * 1000.0,
        freeze_over_100ms_count,
        keyframe_requests_sent,
        input_events_sent: input_counts.0,
        input_events_dropped: input_counts.1,
        audio_packets_received: audio_stats.0,
        audio_packets_lost: audio_stats.1,
        route_kind,
        active_profile_label,
        duration_secs: elapsed.as_secs(),
        user_closed,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    /// 以前的算法：排序后取 `ceil(n·q)-1` 位，用来对照直方图。
    fn exact_percentile(values: &[f64], q: f64) -> Option<f64> {
        if values.is_empty() {
            return None;
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let idx = ((sorted.len() as f64 * q).ceil() as usize).saturating_sub(1).min(sorted.len() - 1);
        Some(sorted[idx])
    }

    // ---- 问题 23：关键帧请求节奏 ----

    /// 模拟 10 ms 节拍，返回发出请求的时刻（相对起点的毫秒）。
    /// `awaiting(t)`：t 时重组器是否在等关键帧；`decoded(t)`：t 之前最近一次解码出帧的时刻。
    fn run_pacer(
        until_ms: u64,
        hold: Duration,
        awaiting: impl Fn(u64) -> Option<u64>,
        decoded: impl Fn(u64) -> Option<u64>,
        mut wants: impl FnMut(u64) -> bool,
    ) -> Vec<u64> {
        let start = Instant::now();
        let at = |t: u64| start + ms(t);
        let mut p = KeyframePacer::new();
        let mut sent = Vec::new();
        for t in (0..=until_ms).step_by(10) {
            let now = at(t);
            let aw = awaiting(t).map(at);
            let dec = decoded(t).map(at);
            p.observe(aw, dec);
            if p.ready(now) {
                let req = wants(t) | p.stalled(now, aw, dec, hold);
                if req {
                    p.on_sent(now);
                    sent.push(t);
                }
            }
        }
        sent
    }

    #[test]
    fn keyframe_held_in_smooth_buffer_does_not_trigger_more_requests() {
        // 流畅模式缓冲 150 ms + 负声音偏移 200 ms：t=0 丢帧要关键帧，t=40 收齐，t=40+350=390 才解码出来
        let hold = video_hold(Some(ms(150)), -200);
        assert_eq!(hold, ms(350));
        let sent = run_pacer(
            1000,
            hold,
            |t| (t < 40).then_some(0),
            |t| (t >= 390).then_some(390),
            |t| t == 0,
        );
        assert_eq!(sent, vec![0], "合法的缓冲等待里不应再要关键帧");
    }

    #[test]
    fn buffered_keyframe_triggers_extra_request_without_hold() {
        // 同样的场景不扣缓冲（hold=0）：150 ms 时会多要一次，说明 hold 确实起作用
        let sent = run_pacer(1000, Duration::ZERO, |t| (t < 40).then_some(0), |t| (t >= 390).then_some(390), |t| t == 0);
        assert!(sent.len() >= 2, "{sent:?}");
    }

    #[test]
    fn real_stall_backs_off_even_after_keyframe_was_assembled() {
        // 关键帧收齐了但一直解码不出来（解码器坏了）：间隔要越拉越长，而不是每次都从 150 ms 算起
        let hold = ms(100);
        let sent = run_pacer(5000, hold, |t| (t < 40).then_some(0), |_| None, |t| t == 0);
        let gaps: Vec<u64> = sent.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps.len() >= 3, "{sent:?}");
        assert!(gaps.windows(2).all(|g| g[1] >= g[0]), "间隔应不减: {gaps:?}");
        assert!(gaps[2] > gaps[0], "间隔应变长: {gaps:?}");
        // 每次都扣掉了合法等待
        assert!(gaps.iter().all(|&g| g >= 150 + 100), "{gaps:?}");
    }

    #[test]
    fn missing_keyframe_retries_with_doubling_interval() {
        // 关键帧一直没收齐：150、300、600、1200……
        let sent = run_pacer(4000, ms(150), |_| Some(0), |_| None, |t| t == 0);
        assert_eq!(&sent[..4], &[0, 150, 450, 1050]);
    }

    #[test]
    fn backoff_resets_only_after_a_frame_is_decoded() {
        let start = Instant::now();
        let at = |t: u64| start + ms(t);
        let mut p = KeyframePacer::new();
        p.on_sent(at(0));
        p.observe(Some(at(0)), None);
        assert!(p.stalled(at(150), Some(at(0)), None, Duration::ZERO));
        p.on_sent(at(150));
        assert_eq!(p.stall_threshold(), ms(300));
        // 关键帧收齐了但还没解码：不算恢复
        p.observe(None, Some(at(100)));
        assert!(!p.recovered);
        // 解码出了请求之后的帧：恢复，下次请求从 150 ms 算起
        p.observe(None, Some(at(200)));
        assert!(p.recovered);
        assert!(p.ready(at(250)));
        p.on_sent(at(260));
        assert_eq!(p.stall_threshold(), KEYFRAME_STALL_THRESHOLD);
    }

    #[test]
    fn video_hold_ignores_positive_offset() {
        assert_eq!(video_hold(None, 0), Duration::ZERO);
        assert_eq!(video_hold(None, 120), Duration::ZERO);
        assert_eq!(video_hold(Some(ms(30)), -50), ms(80));
    }

    // ---- 问题 26：音频丢包统计 ----

    fn audio(seqs: &[u32]) -> (u64, u64) {
        let mut c = AudioLossCounter::default();
        for &s in seqs {
            c.on_packet(s);
        }
        (c.received, c.lost)
    }

    #[test]
    fn audio_reordering_does_not_double_count() {
        assert_eq!(audio(&[1, 2, 3, 4, 5]), (5, 0));
        assert_eq!(audio(&[1, 2, 4, 5]), (4, 1));
        // 晚到的补回来，不算丢
        assert_eq!(audio(&[1, 2, 4, 3, 5]), (5, 0));
        assert_eq!(audio(&[1, 5, 2, 3, 4, 6]), (6, 0));
    }

    #[test]
    fn audio_copies_are_counted_once() {
        // 主机在丢包时重复发声音包
        assert_eq!(audio(&[1, 2, 1, 3, 2, 3]), (3, 0));
        // 原包丢了、副本补上；副本到得晚几号都一样
        assert_eq!(audio(&[1, 3, 2, 2, 4]), (4, 0));
        assert_eq!(audio(&[u32::MAX, 1, 0, 0, u32::MAX]), (3, 0));
    }

    #[test]
    fn audio_seq_wraparound_is_safe() {
        assert_eq!(audio(&[u32::MAX - 1, u32::MAX, 0, 1]), (4, 0));
        assert_eq!(audio(&[u32::MAX - 1, 1]), (2, 2));
        // 环绕处乱序
        assert_eq!(audio(&[u32::MAX - 1, 0, u32::MAX, 1]), (4, 0));
    }

    #[test]
    fn audio_large_jumps_resync_without_counting() {
        // 往前跳太远、往回跳太远（序号重来）都不计丢包，从新位置接着数
        assert_eq!(audio(&[10, 50_000, 50_001]), (3, 0));
        assert_eq!(audio(&[50_000, 3, 4, 6]), (4, 1));
    }

    // ---- 问题 27：接收报告的窗口 ----

    #[test]
    fn short_report_window_is_skipped() {
        // 第一个视频包到了 1 ms 就到报告时刻：以前算出 120 KB × 8 / 1 ms = 960 Mbps
        assert_eq!(report_rx_kbps(120_000, ms(1)), None);
        assert_eq!(report_rx_kbps(120_000, Duration::ZERO), None);
        assert_eq!(report_rx_kbps(120_000, ms(199)), None);
        assert_eq!(report_rx_kbps(125_000, ms(500)), Some(2000));
        assert_eq!(report_rx_kbps(0, ms(500)), Some(0));
        assert_eq!(report_rx_kbps(u64::MAX, ms(500)), Some(u32::MAX));
    }

    // ---- 问题 28：键鼠发送队列 ----

    fn mv(x: u16) -> InputEvent {
        InputEvent::MouseMove { x, y: 0 }
    }

    fn key(hid: u16, down: bool) -> InputEvent {
        InputEvent::Key { hid, down }
    }

    #[tokio::test]
    async fn text_batch_is_queued_in_order_or_rejected_as_a_whole() {
        let (sender, mut receiver) = input_channel();
        let text = [InputEvent::Text('同'), InputEvent::Text('同'), InputEvent::Text('✨')];
        sender.send(key(42, true));
        assert!(sender.try_send_batch(&text));
        assert!(!sender.try_send_batch(&vec![InputEvent::Text('字'); INPUT_QUEUE_CAP]));
        sender.send(key(42, false));
        assert_eq!(receiver.recv().await.unwrap(), [key(42, true), text[0], text[1], text[2], key(42, false)]);
        drop(receiver);
        assert!(!sender.try_send_batch(&text));
    }

    #[test]
    fn input_queue_never_leaves_keys_held() {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut below = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        fn replay(events: Vec<InputEvent>, held: &mut std::collections::HashSet<u16>) {
            for ev in events {
                match ev {
                    InputEvent::Key { hid, down: true } => drop(held.insert(hid)),
                    InputEvent::Key { hid, down: false } => drop(held.remove(&hid)),
                    InputEvent::ReleaseAll => held.clear(),
                    _ => {}
                }
            }
        }
        for round in 0..50 {
            let mut q = InputQueue::default();
            // 主机按着的键；控制端手上按着的键
            let mut host = std::collections::HashSet::new();
            let mut local = std::collections::HashSet::new();
            for _ in 0..4000 {
                match below(3000) {
                    // 发送任务很少取，队列经常是满的
                    0 => replay(q.take(), &mut host),
                    1 => {
                        local.clear();
                        q.push(InputEvent::ReleaseAll);
                    }
                    n if n < 300 => q.push(InputEvent::MouseMove { x: n as u16, y: 0 }),
                    _ => {
                        let hid = below(2000) as u16;
                        let down = !local.remove(&hid);
                        if down {
                            local.insert(hid);
                        }
                        q.push(InputEvent::Key { hid, down });
                    }
                }
            }
            for hid in local.drain() {
                q.push(InputEvent::Key { hid, down: false });
            }
            replay(q.take(), &mut host);
            assert!(host.is_empty(), "round {round}: {} keys held", host.len());
        }
    }

    #[test]
    fn input_queue_coalesces_adjacent_moves() {
        let mut q = InputQueue::default();
        for ev in [mv(1), mv(2), key(4, true), mv(3), mv(4)] {
            q.push(ev);
        }
        assert_eq!(q.take(), vec![mv(2), key(4, true), mv(4)]);
        assert_eq!(q.dropped, 0);
        assert!(q.take().is_empty());
    }

    #[test]
    fn input_queue_sums_and_saturates_relative_moves_and_evicts_them_first() {
        let rel = |dx, dy| InputEvent::MouseMoveRel { dx, dy };
        let mut q = InputQueue::default();
        for ev in [
            rel(0, 0),
            rel(10, -5),
            rel(3, 2),
            key(4, true),
            rel(i16::MAX, i16::MIN),
            rel(100, -100),
        ] {
            q.push(ev);
        }
        assert_eq!(q.take(), vec![rel(13, -3), key(4, true), rel(i16::MAX, i16::MIN)]);
        for ev in [key(4, false), rel(3, -1), rel(-3, 1)] {
            q.push(ev);
        }
        assert_eq!(q.take(), vec![key(4, false)]);
        assert_eq!(q.dropped, 0);

        q.push(rel(5, 5));
        for i in 0..(INPUT_QUEUE_CAP - 1) {
            q.push(key(i as u16, i % 2 == 0));
        }
        assert_eq!(q.events.len(), INPUT_QUEUE_CAP);
        q.push(key(9999, false));
        assert_eq!(q.dropped, 1);
        assert!(!q.events.iter().any(|e| matches!(e, InputEvent::MouseMoveRel { .. })));
        assert_eq!(q.events.back(), Some(&key(9999, false)));
    }

    #[test]
    fn full_input_queue_drops_moves_first_and_counts() {
        let mut q = InputQueue::default();
        q.push(mv(0));
        for i in 0..(INPUT_QUEUE_CAP - 1) {
            q.push(key(i as u16, i % 2 == 0));
        }
        assert_eq!(q.events.len(), INPUT_QUEUE_CAP);
        // 满了：先丢最早的鼠标移动，按键留着
        q.push(key(9999, false));
        assert_eq!(q.dropped, 1);
        assert_eq!(q.events.len(), INPUT_QUEUE_CAP);
        assert!(!q.events.iter().any(|e| matches!(e, InputEvent::MouseMove { .. })));
        assert_eq!(q.events.back(), Some(&key(9999, false)));
        // 没有可丢的移动了：新来的事件被丢，计数，队列不再长
        q.push(mv(7));
        q.push(key(1, true));
        assert_eq!(q.dropped, 3);
        assert_eq!(q.events.len(), INPUT_QUEUE_CAP);
    }

    #[test]
    fn input_queue_never_grows_past_cap_with_moves() {
        let mut q = InputQueue::default();
        for i in 0..10_000u32 {
            q.push(mv(i as u16));
            q.push(InputEvent::Wheel { dx: 0, dy: 120 });
        }
        assert!(q.events.len() <= INPUT_QUEUE_CAP);
        assert!(q.dropped > 0);
    }

    // ---- 问题 31a：固定内存的分位数 ----

    #[test]
    fn histogram_buckets_are_monotonic_and_in_range() {
        let mut prev = 0usize;
        for us in (0..5_000u64).chain([1 << 20, (1 << 32) - 1, 1 << 40, u64::MAX]) {
            let b = Histogram::bucket(us);
            assert!(b < HIST_BUCKETS, "{us} -> {b}");
            assert!(b >= prev || us > 5_000, "{us}");
            prev = b;
            let v = Histogram::bucket_value_us(b);
            if us < (HIST_LINEAR << HIST_OCTAVES) {
                assert!((v as f64 - us as f64).abs() <= (us as f64 * 0.002).max(0.5), "{us} -> {v}");
            }
        }
    }

    #[test]
    fn histogram_percentiles_match_exact_ones() {
        let mut rng = SplitMix64(42);
        let mut values = Vec::new();
        let mut h = Histogram::default();
        for _ in 0..50_000 {
            // 0.05～400 ms，偏向小值
            let v = 0.05 + rng.next_f64().powi(3) * 400.0;
            values.push(v);
            h.record(v);
        }
        for q in [0.0, 0.5, 0.95, 0.99, 1.0] {
            let exact = exact_percentile(&values, q).unwrap();
            let approx = h.percentile(q).unwrap();
            assert!((approx - exact).abs() <= exact * 0.003 + 0.001, "q={q} exact={exact} approx={approx}");
        }
    }

    #[test]
    fn histogram_small_and_edge_inputs() {
        let mut h = Histogram::default();
        assert_eq!(h.percentile(0.5), None);
        assert!(h.counts.is_empty(), "没数据时不分配");
        h.record(f64::NAN);
        assert_eq!(h.percentile(0.5), None);
        for v in [3.0, 1.0, 2.0] {
            h.record(v);
        }
        let near = |a: Option<f64>, b: f64| a.is_some_and(|a| (a - b).abs() <= b * 0.002);
        assert!(near(h.percentile(0.5), 2.0), "{:?}", h.percentile(0.5));
        assert!(near(h.percentile(0.95), 3.0), "{:?}", h.percentile(0.95));
        assert!(near(h.percentile(0.0), 1.0), "{:?}", h.percentile(0.0));
        h.record(-5.0);
        assert_eq!(h.percentile(0.0), Some(0.0));
        assert_eq!(h.counts.len(), HIST_BUCKETS);
    }
}

#[cfg(test)]
mod review_regressions {
    use super::*;

    #[test]
    fn review_full_queue_preserves_release() {
        let mut q = InputQueue::default();
        for _ in 0..INPUT_QUEUE_CAP {
            q.push(InputEvent::Wheel { dx: 0, dy: 120 });
        }
        q.push(InputEvent::Key {
            hid: 0xe0,
            down: false,
        });
        q.push(InputEvent::ReleaseAll);
        let dropped = q.dropped;
        let events = q.take();
        assert!(
            events.iter().any(|e| matches!(
                e,
                InputEvent::ReleaseAll
                    | InputEvent::Key {
                        hid: 0xe0,
                        down: false
                    }
            )),
            "queue returned {} events, dropped {dropped}, neither release survived",
            events.len()
        );
    }

    #[tokio::test]
    async fn can_cancel_before_host_state() {
        struct Waiting(tokio::sync::oneshot::Receiver<()>);
        impl VideoSink for Waiting {
            fn push_encoded(&mut self, _: &CompletedFrame) -> Result<()> {
                panic!("未收到主机状态时不应该开流")
            }
            fn drain_decode_samples(&mut self) -> Vec<crate::DecodeSample> {
                vec![]
            }
            fn poll_ui_action(&mut self) -> Option<UiAction> {
                self.0.try_recv().ok().map(|_| UiAction::Quit)
            }
        }
        let host = stream_proto::LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = host.local_addr();
        let (cancel, event) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let conn = host.accept().await.unwrap().await.unwrap();
            let (_tx, mut rx) = conn.accept_bi().await.unwrap();
            assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
            cancel.send(()).unwrap();
            conn.closed().await;
        });
        let (endpoint, conn) = stream_proto::connect_lan(addr).await.unwrap();
        let session = run_client_session(&endpoint, conn.clone(), Box::new(Waiting(event)), ClientOptions::default());
        let summary = tokio::time::timeout(Duration::from_secs(2), session).await.unwrap().unwrap();
        assert!(summary.user_closed);
        conn.close(0u32.into(), b"done");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn review_follow_host_after_layout_change() {
        struct Sink;
        impl VideoSink for Sink {
            fn push_encoded(&mut self, _: &CompletedFrame) -> Result<()> {
                Ok(())
            }
            fn drain_decode_samples(&mut self) -> Vec<crate::DecodeSample> {
                vec![]
            }
        }
        let server = stream_proto::LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let host = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
            let _ = read_control(&mut rx).await.unwrap();
            let state = |h| ControlMessage::HostState {
                monitors: vec![MonitorInfo {
                    index: 0,
                    name: "M1".into(),
                    width: h * 16 / 9,
                    height: h,
                    is_primary: true,
                }],
                active_monitor: 0,
                active_profile: VideoProfile {
                    height: 2160,
                    ..Default::default()
                },
                capabilities: Default::default(),
            };
            write_control(&mut tx, &state(2160)).await.unwrap();
            loop {
                if let ControlMessage::StartStream { profile, .. } = read_control(&mut rx).await.unwrap() {
                    assert_eq!(profile.height, 2160);
                    break;
                }
            }
            write_control(&mut tx, &state(1080)).await.unwrap();
            let mut heartbeats = 0;
            let mut requested = None;
            while heartbeats < 3 {
                match read_control(&mut rx).await.unwrap() {
                    ControlMessage::SetProfile { profile } => {
                        requested = Some(profile.height);
                        break;
                    }
                    ControlMessage::Heartbeat { .. } => heartbeats += 1,
                    _ => {}
                }
            }
            conn.close(0u32.into(), b"done");
            requested
        });
        let (ep, conn) = stream_proto::connect_lan(addr).await.unwrap();
        let client = tokio::spawn(async move {
            let opts = ClientOptions { follow_host_resolution: true, ..Default::default() };
            run_client_session(&ep, conn, Box::new(Sink), opts).await
        });
        let actual = tokio::time::timeout(Duration::from_secs(5), host)
            .await
            .unwrap()
            .unwrap();
        client.await.unwrap().unwrap();
        assert_eq!(
            actual,
            Some(1080),
            "no profile update after 2160p to 1080p change"
        );
    }
}
