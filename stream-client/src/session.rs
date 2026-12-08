//! 控制端 QUIC 会话：握手、时钟同步、重组/FEC/NACK、解码调度与统计汇总。

use std::{
    collections::VecDeque,
    net::IpAddr,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::Serialize;
use stream_proto::{
    Capabilities, ClockSync, Codec, ControlMessage, CursorShape, Datagram, FrameReassembler,
    InputEvent,
    MonitorInfo, VideoProfile, choose_codec,
    clock::MonotonicClock,
    control::{PROTOCOL_VERSION, read_control, write_control},
    datagram::ClockPing,
    input::{INPUT_EVENT_LEN, STREAM_TAG_INPUT, coalesce_moves},
};
use tokio::sync::mpsc;

use crate::{HudSnapshot, RouteKind, UiAction, VideoSink};

/// 心跳与对时探测共用这个节拍（需求：两者都是每 500ms 一次）
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);
const HUD_INTERVAL: Duration = Duration::from_millis(250);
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
}

/// 根据主机当前显示器的物理像素高度，挑出不超过它的最高支持档位（避免把小屏幕放大后再传）。
pub fn follow_host_height(monitors: &[MonitorInfo], active_monitor: i32) -> u16 {
    let target = monitors
        .iter()
        .find(|m| i64::from(m.index) == i64::from(active_monitor))
        .or_else(|| monitors.iter().find(|m| m.is_primary))
        .or_else(|| monitors.first())
        .map_or(1080, |m| m.height);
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

/// 被串流的显示器的像素宽度（序号 -1 表示主屏）；用于把远端光标缩放到和画面一致。
fn source_width_px(monitors: &[MonitorInfo], active_monitor: i32) -> u32 {
    monitors
        .iter()
        .find(|m| i64::from(m.index) == i64::from(active_monitor))
        .or_else(|| monitors.iter().find(|m| m.is_primary))
        .or_else(|| monitors.first())
        .map_or(0, |m| m.width)
}

/// 对方地址是不是局域网地址（私有、链路本地或回环）。编码协商按这个区分局域网和公网。
fn is_lan_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
            // fc00::/7 唯一本地地址、fe80::/10 链路本地地址
            None => {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        },
    }
}

fn codec_list(codecs: &[Codec]) -> String {
    codecs.iter().map(|c| c.label()).collect::<Vec<_>>().join(" / ")
}

/// 没有键鼠来源时永远挂起，让 select! 的这个分支不触发。
async fn recv_input(rx: &mut Option<mpsc::UnboundedReceiver<InputEvent>>) -> Option<InputEvent> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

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

pub async fn run_client_session(
    conn: quinn::Connection,
    mut sink: Box<dyn VideoSink>,
    opts: ClientOptions,
) -> Result<ClientSessionSummary> {
    let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await.context("打开控制流失败")?;
    let client_caps = Capabilities { codecs: sink.supported_codecs(), ..opts.capabilities.clone() };
    write_control(
        &mut ctrl_tx,
        &ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: "client".into(),
            capabilities: client_caps.clone(),
        },
    )
    .await?;

    let host_state = read_control(&mut ctrl_rx).await?;
    let (monitors, mut active_monitor, mut active_profile, host_caps) = match host_state {
        ControlMessage::HostState {
            monitors,
            active_monitor,
            active_profile,
            capabilities,
        } => (monitors, active_monitor, active_profile, capabilities),
        other => anyhow::bail!("主机首条回复不是 HostState: {other:?}"),
    };

    if opts.desired_profile.is_valid() {
        active_profile = opts.desired_profile;
    }
    if opts.desired_monitor != -1 {
        active_monitor = opts.desired_monitor;
    }
    let mut follow_host = opts.follow_host_resolution;
    if follow_host {
        active_profile.height = follow_host_height(&monitors, active_monitor);
    }
    // 编码协商：用户指定的优先，否则局域网用 H.264、公网优先 HEVC
    let route_kind = RouteKind::from_ip(conn.remote_address().ip());
    let is_lan = is_lan_addr(conn.remote_address().ip());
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
        diag::warn!("client: 对方或本机不支持 {wanted}，改用 {codec}");
    }
    diag::warn!(
        "client: 视频编码 {codec}（{}，主机支持 {}，本机支持 {}）",
        route_kind.label(),
        codec_list(&host_caps.codecs),
        codec_list(&client_caps.codecs),
    );
    active_profile.codec = codec;

    write_control(
        &mut ctrl_tx,
        &ControlMessage::StartStream {
            profile: active_profile,
            monitor_index: active_monitor,
        },
    )
    .await?;

    // 键鼠输入：独立的可靠单向流，首字节标明类型
    let mut input_rx = sink.take_input_events();
    let mut input_tx = if input_rx.is_some() {
        let mut tx = conn.open_uni().await.context("打开键鼠输入流失败")?;
        tx.write_all(&[STREAM_TAG_INPUT]).await.context("写入键鼠输入流失败")?;
        Some(tx)
    } else {
        None
    };
    let mut input_events_sent = 0u64;

    let mut audio_enabled = opts.audio;
    if audio_enabled {
        write_control(&mut ctrl_tx, &ControlMessage::SetAudio { enabled: true }).await?;
    }
    let mut audio_stats = (0u64, 0u64); // (收到, 丢失)
    let mut audio_next_seq: Option<u32> = None;

    // 独立控制流读任务
    let (ctrl_in_tx, mut ctrl_in_rx) = mpsc::channel::<Result<ControlMessage>>(64);
    tokio::spawn(async move {
        loop {
            let msg = read_control(&mut ctrl_rx).await;
            let is_err = msg.is_err();
            if ctrl_in_tx.send(msg).await.is_err() || is_err {
                break;
            }
        }
    });

    let clock = MonotonicClock::new();
    let mut clock_sync = ClockSync::default();
    let mut ping_seq = 1u64;
    // 启动时连续发 3 次 ClockPing 加速初始时钟锁定
    for _ in 0..3 {
        let ping = ClockPing {
            seq: ping_seq,
            client_tx_us: clock.now_us(),
        };
        ping_seq += 1;
        let _ = conn.send_datagram(ping.encode());
    }

    let initial_jitter = if active_profile.height >= 2160 {
        opts.jitter_ms.max(45)
    } else {
        opts.jitter_ms
    };
    let mut reassembler = FrameReassembler::new(Duration::from_millis(initial_jitter));
    let mut prng = SplitMix64(0x2026_1204_cafe_babe);

    let mut hb_seq = 1u64;
    let mut tick_10ms = tokio::time::interval(Duration::from_millis(10));
    let mut tick_500ms = tokio::time::interval(HEARTBEAT_INTERVAL);
    let mut tick_hud = tokio::time::interval(HUD_INTERVAL);
    // 每秒写一行日志用的计数
    let mut stat_frames = 0u64;
    let mut stat_at = Instant::now();
    diag::log!("client: 会话开始，主机 {}，档位 {}", conn.remote_address(), active_profile.display_label());

    let mut capture_samples: Vec<f64> = Vec::new();
    let mut encode_samples: Vec<f64> = Vec::new();
    let mut decode_samples: Vec<f64> = Vec::new();
    let mut cap_to_dec_samples: Vec<f64> = Vec::new();
    let mut present_samples: Vec<f64> = Vec::new();
    let mut rtt_samples: Vec<f64> = Vec::new();

    let mut latest_capture_ms: Option<f64> = None;
    let mut latest_encode_ms: Option<f64> = None;
    let mut latest_decode_ms: Option<f64> = None;
    let mut latest_cap_to_dec_ms: Option<f64> = None;
    let mut latest_present_ms: Option<f64> = None;

    let mut bytes_window: VecDeque<(Instant, usize)> = VecDeque::new();
    let mut decoded_window: VecDeque<Instant> = VecDeque::new();
    let mut total_rx_bytes = 0u64;
    let session_start = Instant::now();
    let mut frames_decoded = 0u64;
    let mut last_decoded_at: Option<Instant> = None;
    let mut longest_decoded_gap = Duration::ZERO;
    let mut freeze_over_100ms = 0u64;

    let mut keyframe_requests_sent = 0u64;
    let mut last_keyframe_sent_at: Option<Instant> = None;
    let mut kf_backoff = 0u32;
    // 上一次请求之后，画面是否恢复过（不再处于"等关键帧"状态）
    let mut kf_recovered = true;
    let mut next_switch_idx = 0usize;
    let mut sorted_switches = opts.switch_schedule.clone();
    sorted_switches.sort_by_key(|(f, _)| *f);

    let mut monitors_list: Vec<MonitorInfo> = monitors;
    // 最近一次收到的远端光标形状：切屏后要按新显示器的尺寸重新缩放
    let mut remote_cursor: Option<CursorShape> = None;

    loop {
        tokio::select! {
            ctrl_msg = ctrl_in_rx.recv() => {
                match ctrl_msg {
                    Some(Ok(ControlMessage::HostStats { capture_us, encode_us, profile, .. })) => {
                        let cap_ms = f64::from(capture_us) / 1000.0;
                        let enc_ms = f64::from(encode_us) / 1000.0;
                        latest_capture_ms = Some(cap_ms);
                        latest_encode_ms = Some(enc_ms);
                        capture_samples.push(cap_ms);
                        encode_samples.push(enc_ms);
                        active_profile = profile;
                        let j = if profile.height >= 2160 { opts.jitter_ms.max(45) } else { opts.jitter_ms };
                        reassembler.set_jitter_timeout(Duration::from_millis(j));
                    }
                    // 主机在显示器插拔后推送最新列表，刷新菜单
                    Some(Ok(ControlMessage::HostState { monitors, active_monitor: am, .. })) => {
                        monitors_list = monitors;
                        active_monitor = am;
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
                            Err(err) => diag::warn!("client: 忽略无效的光标形状: {err:#}"),
                        }
                    }
                    Some(Ok(ControlMessage::CursorVisible { visible })) => {
                        sink.set_remote_cursor_visible(visible);
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => break,
                }
            }

            ev = recv_input(&mut input_rx) => {
                let Some(first) = ev else {
                    input_rx = None;
                    continue;
                };
                // 一次取完已排队的事件，连续的鼠标移动只发最后一个
                let mut batch = vec![first];
                if let Some(rx) = input_rx.as_mut() {
                    while let Ok(more) = rx.try_recv() {
                        batch.push(more);
                    }
                }
                coalesce_moves(&mut batch);
                if let Some(tx) = input_tx.as_mut() {
                    let mut buf = Vec::with_capacity(batch.len() * INPUT_EVENT_LEN);
                    for ev in &batch {
                        buf.extend_from_slice(&ev.encode());
                    }
                    if tx.write_all(&buf).await.is_ok() {
                        input_events_sent += batch.len() as u64;
                    } else {
                        diag::warn!("client: 键鼠输入流已断开，停止发送键鼠");
                        input_tx = None;
                        input_rx = None;
                    }
                }
            }

            dg = conn.read_datagram() => {
                let Ok(bytes) = dg else { break };
                let now = Instant::now();
                let Ok(msg) = Datagram::decode(&bytes) else { continue };
                match msg {
                    Datagram::ClockPong(pong) => {
                        clock_sync.on_pong(pong, clock.now_us(), now);
                        if let Some(rtt) = clock_sync.latest_rtt_ms() {
                            rtt_samples.push(rtt);
                            reassembler.set_rtt(Duration::from_secs_f64(rtt / 1000.0));
                        }
                    }
                    Datagram::VideoShard(shard) => {
                        if prng.should_drop(opts.simulated_loss) {
                            continue;
                        }
                        let pkt_len = bytes.len();
                        total_rx_bytes += pkt_len as u64;
                        bytes_window.push_back((now, pkt_len));
                        let (frames, nacks) = reassembler.push_shard(shard, now);
                        for nack in nacks {
                            let _ = conn.send_datagram(nack.encode());
                        }
                        for f in frames {
                            sink.push_encoded(&f)?;
                        }
                    }
                    Datagram::VideoFec(fec) => {
                        if prng.should_drop(opts.simulated_loss) {
                            continue;
                        }
                        let pkt_len = bytes.len();
                        total_rx_bytes += pkt_len as u64;
                        bytes_window.push_back((now, pkt_len));
                        let (frames, nacks) = reassembler.push_fec(fec, now);
                        for nack in nacks {
                            let _ = conn.send_datagram(nack.encode());
                        }
                        for f in frames {
                            sink.push_encoded(&f)?;
                        }
                    }
                    Datagram::Audio(pkt) => {
                        // 只统计向前的跳号；乱序晚到的包照样交给后端，由它决定播不播
                        if let Some(expected) = audio_next_seq {
                            let gap = pkt.seq.wrapping_sub(expected);
                            if gap < 1000 {
                                audio_stats.1 += u64::from(gap);
                            }
                        }
                        audio_next_seq = Some(pkt.seq.wrapping_add(1));
                        audio_stats.0 += 1;
                        sink.push_audio(pkt.seq, &pkt.payload);
                    }
                    _ => {}
                }
            }

            _ = tick_10ms.tick() => {
                let now = Instant::now();
                let (frames, nacks) = reassembler.tick(now);
                for nack in nacks {
                    let _ = conn.send_datagram(nack.encode());
                }
                for f in frames {
                    sink.push_encoded(&f)?;
                }

                // 拉取已完成解码的样本
                let now = Instant::now();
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
                    decoded_window.push_back(ds.decoded_at);
                    frames_decoded += 1;
                    latest_decode_ms = Some(ds.decode_ms);
                    decode_samples.push(ds.decode_ms);

                    let decoded_client_us = client_now_us
                        .saturating_sub(now.saturating_duration_since(ds.decoded_at).as_micros() as u64);
                    if let Some(c2d) =
                        clock_sync.elapsed_since_host_capture_ms(ds.capture_ts_us, decoded_client_us)
                    {
                        latest_cap_to_dec_ms = Some(c2d);
                        cap_to_dec_samples.push(c2d);
                    }
                }

                for ps in sink.drain_present_samples() {
                    if ps.presented_ns >= ps.decode_done_ns {
                        let ms = (ps.presented_ns - ps.decode_done_ns) as f64 / 1_000_000.0;
                        latest_present_ms = Some(ms);
                        present_samples.push(ms);
                    }
                }

                if sink.take_keyframe_request() {
                    reassembler.force_resync(now);
                }
                // 丢帧触发关键帧请求；等关键帧（或请求后仍无新解码帧）超过 150ms 则重发。
                // 冷却只在这里做一次：冷却期内不取标记，标记留到冷却结束再发。
                // 上一次请求的关键帧还没完整收到之前，再请求的间隔逐次加倍（150 ms、300 ms……最长 2.4 秒）。
                // 每次请求主机都会发一个很大的关键帧。公网实测（4K）：一次小丢包之后按固定 100 ms 连发请求，
                // 主机每秒发十几个关键帧、码率冲到 60 Mbps，把线路挤到丢包 50%，关键帧更到不了，
                // 画面卡了 10 秒。所以关键帧没到时必须等，不能因为又丢了帧就马上再要。
                let stall_threshold = KEYFRAME_STALL_THRESHOLD * (1u32 << kf_backoff.min(4));
                if reassembler.awaiting_keyframe_since().is_none() {
                    kf_recovered = true;
                }
                let min_gap = if kf_recovered { KEYFRAME_COOLDOWN } else { stall_threshold };
                // 已经有一个关键帧在路上（收到了一部分，正在补缺的分片）时不再要新的
                if !reassembler.keyframe_in_progress(now)
                    && last_keyframe_sent_at.is_none_or(|t| now.saturating_duration_since(t) >= min_gap)
                {
                    let mut req_kf = reassembler.take_keyframe_request();
                    if let Some(since) = reassembler.awaiting_keyframe_since() {
                        let ref_t = last_keyframe_sent_at.map_or(since, |t| t.max(since));
                        if now.saturating_duration_since(ref_t) >= stall_threshold {
                            req_kf = true;
                        }
                    }
                    if let Some(last_kf) = last_keyframe_sent_at
                        && last_decoded_at.is_none_or(|d| d < last_kf)
                        && now.saturating_duration_since(last_kf) >= stall_threshold
                    {
                        req_kf = true;
                    }
                    if req_kf {
                        // 上次请求的关键帧到了没有：没到就继续拉长间隔，到过就从头算
                        kf_backoff = if kf_recovered { 0 } else { kf_backoff + 1 };
                        kf_recovered = false;
                        last_keyframe_sent_at = Some(now);
                        keyframe_requests_sent += 1;
                        diag::log!("client: 请求关键帧（第 {keyframe_requests_sent} 次），已解码 {frames_decoded} 帧");
                        let _ = write_control(&mut ctrl_tx, &ControlMessage::RequestKeyframe).await;
                    }
                }

                // 自动化切换档位计划（用于 bench --switch-test）
                while let Some((trigger_frame, next_prof)) = sorted_switches.get(next_switch_idx).copied() {
                    if frames_decoded >= trigger_frame {
                        next_switch_idx += 1;
                        active_profile = next_prof;
                        let _ = write_control(&mut ctrl_tx, &ControlMessage::SetProfile { profile: next_prof }).await;
                    } else {
                        break;
                    }
                }

                // 轮询控制端界面动作
                while let Some(action) = sink.poll_ui_action() {
                    match action {
                        UiAction::SetProfile(mut profile) => {
                            // 界面切分辨率/帧率/画质时，若编码未指定或不支持则沿用当前编码
                            if !available_codecs.contains(&profile.codec) {
                                profile.codec = active_profile.codec;
                            }
                            if profile.height != active_profile.height {
                                follow_host = false;
                            }
                            if profile != active_profile && profile.is_valid() {
                                active_profile = profile;
                                let _ = write_control(&mut ctrl_tx, &ControlMessage::SetProfile { profile }).await;
                            }
                        }
                        UiAction::SetCodec(codec) => {
                            if available_codecs.contains(&codec) && active_profile.codec != codec {
                                active_profile.codec = codec;
                                let _ = write_control(
                                    &mut ctrl_tx,
                                    &ControlMessage::SetProfile { profile: active_profile },
                                )
                                .await;
                            }
                        }
                        UiAction::SetFollowHostResolution(enable) => {
                            follow_host = enable;
                            if follow_host {
                                let target_h = follow_host_height(&monitors_list, active_monitor);
                                if active_profile.height != target_h {
                                    active_profile.height = target_h;
                                    let _ = write_control(
                                        &mut ctrl_tx,
                                        &ControlMessage::SetProfile { profile: active_profile },
                                    )
                                    .await;
                                }
                            }
                        }
                        UiAction::SetMonitor(monitor_index) => {
                            if monitor_index != active_monitor {
                                active_monitor = monitor_index;
                                let _ = write_control(&mut ctrl_tx, &ControlMessage::SetMonitor { monitor_index }).await;
                                if follow_host {
                                    let target_h = follow_host_height(&monitors_list, active_monitor);
                                    if active_profile.height != target_h {
                                        active_profile.height = target_h;
                                        let _ = write_control(
                                            &mut ctrl_tx,
                                            &ControlMessage::SetProfile { profile: active_profile },
                                        )
                                        .await;
                                    }
                                }
                                if let Some(shape) = &remote_cursor {
                                    sink.set_remote_cursor(shape, source_width_px(&monitors_list, active_monitor));
                                }
                            }
                        }
                        UiAction::SetControl(on) => {
                            // 控制时本地绘制光标（没有视频延迟），仅观看时让主机把光标画进视频
                            let _ = write_control(&mut ctrl_tx, &ControlMessage::SetCursorMode { embedded: !on }).await;
                        }
                        UiAction::SetAudio(enabled) => {
                            if audio_enabled != enabled {
                                audio_enabled = enabled;
                                let _ = write_control(&mut ctrl_tx, &ControlMessage::SetAudio { enabled }).await;
                            }
                        }
                        UiAction::Quit => {
                            let _ = write_control(&mut ctrl_tx, &ControlMessage::StopStream).await;
                            sink.finish()?;
                            return Ok(finalize_summary(
                                &mut reassembler,
                                now,
                                total_rx_bytes,
                                session_start.elapsed(),
                                frames_decoded,
                                &capture_samples,
                                &encode_samples,
                                &decode_samples,
                                &cap_to_dec_samples,
                                &rtt_samples,
                                &present_samples,
                                longest_decoded_gap,
                                freeze_over_100ms,
                                keyframe_requests_sent,
                                input_events_sent,
                                audio_stats,
                                route_kind,
                                active_profile.display_label(),
                                true,
                            ));
                        }
                    }
                }

                if let Some(limit) = opts.max_frames
                    && frames_decoded >= limit
                {
                    break;
                }
            }

            _ = tick_500ms.tick() => {
                let _ = write_control(&mut ctrl_tx, &ControlMessage::Heartbeat { seq: hb_seq }).await;
                hb_seq += 1;
                // 对时探测与心跳同一节拍（每 500ms），不再额外判断间隔，避免定时器抖动跳过一次
                let ping = ClockPing {
                    seq: ping_seq,
                    client_tx_us: clock.now_us(),
                };
                ping_seq += 1;
                let _ = conn.send_datagram(ping.encode());
            }

            _ = tick_hud.tick() => {
                let now = Instant::now();
                while let Some(&(t, _)) = bytes_window.front() {
                    if now.saturating_duration_since(t) > Duration::from_secs(1) {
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
                let recent_bytes: usize = bytes_window.iter().map(|(_, b)| *b).sum();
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
                };
                sink.update_hud(&hud);
                if diag::enabled() && stat_at.elapsed() >= Duration::from_secs(1) {
                    let secs = stat_at.elapsed().as_secs_f64();
                    let ms = |v: Option<f64>| v.map_or("-".to_string(), |v| format!("{v:.1}"));
                    let path = conn.stats().path;
                    diag::log!(
                        "client: 统计 解码 {:.0} 帧/秒，采集到解码 {} ms，解码 {} ms，主机采集 {} ms 编码 {} ms，往返 {} ms，收 {rx_mbps:.2} Mbps，网络丢包 {}% 恢复后 {}%，白要的补发 {} 包，累计关键帧请求 {keyframe_requests_sent}，超过 100 ms 的卡顿 {freeze_over_100ms} 次，声音 收 {} 丢 {}；链路 往返 {:.1} ms，累计丢包 {}/{}",
                        (frames_decoded - stat_frames) as f64 / secs,
                        ms(hud.capture_to_decode_ms),
                        ms(hud.decode_ms),
                        ms(hud.capture_ms),
                        ms(hud.encode_ms),
                        ms(hud.rtt_ms),
                        ms(hud.net_loss_pct),
                        ms(hud.final_loss_pct),
                        loss.packets_rtx_unneeded,
                        audio_stats.0,
                        audio_stats.1,
                        path.rtt.as_secs_f64() * 1000.0,
                        path.lost_packets,
                        path.sent_packets,
                    );
                    stat_frames = frames_decoded;
                    stat_at = Instant::now();
                }
            }
        }
    }

    let _ = write_control(&mut ctrl_tx, &ControlMessage::StopStream).await;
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
        decode_samples.push(ds.decode_ms);
        let decoded_client_us = client_now_us
            .saturating_sub(exit_now.saturating_duration_since(ds.decoded_at).as_micros() as u64);
        if let Some(c2d) =
            clock_sync.elapsed_since_host_capture_ms(ds.capture_ts_us, decoded_client_us)
        {
            cap_to_dec_samples.push(c2d);
        }
    }
    for ps in sink.drain_present_samples() {
        if ps.presented_ns >= ps.decode_done_ns {
            present_samples.push((ps.presented_ns - ps.decode_done_ns) as f64 / 1_000_000.0);
        }
    }

    let mut summary = finalize_summary(
        &mut reassembler,
        Instant::now(),
        total_rx_bytes,
        session_start.elapsed(),
        frames_decoded,
        &capture_samples,
        &encode_samples,
        &decode_samples,
        &cap_to_dec_samples,
        &rtt_samples,
        &present_samples,
        longest_decoded_gap,
        freeze_over_100ms,
        keyframe_requests_sent,
        input_events_sent,
        audio_stats,
        route_kind,
        active_profile.display_label(),
        false,
    );
    // 主机带着“主动结束”的理由关掉连接：告诉上层别自动重连
    if let Some(quinn::ConnectionError::ApplicationClosed(close)) = conn.close_reason()
        && stream_proto::host_ended_on_purpose(&close.reason)
    {
        diag::log!("client: 主机主动结束了会话（{}）", String::from_utf8_lossy(&close.reason));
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
    capture_samples: &[f64],
    encode_samples: &[f64],
    decode_samples: &[f64],
    cap_to_dec_samples: &[f64],
    rtt_samples: &[f64],
    present_samples: &[f64],
    longest_decoded_gap: Duration,
    freeze_over_100ms_count: u64,
    keyframe_requests_sent: u64,
    input_events_sent: u64,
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
        capture_ms_median: percentile(capture_samples, 0.50),
        encode_ms_median: percentile(encode_samples, 0.50),
        decode_ms_median: percentile(decode_samples, 0.50),
        decode_ms_p95: percentile(decode_samples, 0.95),
        capture_to_decode_ms_median: percentile(cap_to_dec_samples, 0.50),
        capture_to_decode_ms_p95: percentile(cap_to_dec_samples, 0.95),
        rtt_ms_median: percentile(rtt_samples, 0.50),
        decode_to_present_ms_median: percentile(present_samples, 0.50),
        longest_decoded_gap_ms: longest_decoded_gap.as_secs_f64() * 1000.0,
        freeze_over_100ms_count,
        keyframe_requests_sent,
        input_events_sent,
        audio_packets_received: audio_stats.0,
        audio_packets_lost: audio_stats.1,
        route_kind,
        active_profile_label,
        duration_secs: elapsed.as_secs(),
        user_closed,
        host_ended: false,
    }
}

fn percentile(values: &[f64], q: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let idx = ((sorted.len() as f64 * q).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    Some(sorted[idx])
}
