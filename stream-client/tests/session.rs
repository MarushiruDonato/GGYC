//! Loopback protocol tests. No screen, hardware or network services are needed.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant},
};
use anyhow::Result;
use stream_client::{ClientOptions, DecodeSample, ProfileChange, RemoteCursorPosition, UiAction, VideoSink, run_client_session};
use stream_proto::{
    Capabilities, Codec, CompletedFrame, ControlMessage, LanServer, MonitorInfo, Quality, VideoProfile,
    connect_lan, packetize_frame, read_control, write_control,
};

#[derive(Default)]
struct Sink {
    actions: VecDeque<UiAction>,
    deadline: Option<Instant>,
    decoded: bool,
    finished: Arc<AtomicBool>,
    on_recovery: Option<tokio::sync::oneshot::Sender<()>>,
    cancel_on_recovery: bool,
}

impl VideoSink for Sink {
    fn check_video_health(&mut self, host_recovering: bool) -> Result<()> {
        if host_recovering && let Some(notice) = self.on_recovery.take() {
            notice.send(()).unwrap();
            if self.cancel_on_recovery {
                self.actions.push_back(UiAction::Quit);
            }
        }
        Ok(())
    }

    fn supported_codecs(&self) -> Vec<Codec> { vec![Codec::H264, Codec::Hevc] }

    // The host in these tests lacks position support. It must only see the legacy cursor message.
    fn supports_cursor_position(&self) -> bool { true }

    fn push_encoded(&mut self, frame: &CompletedFrame) -> Result<()> {
        assert_eq!(frame.codec, Codec::Hevc);
        assert_eq!(frame.payload.as_ref(), b"keyframe");
        self.deadline = Some(Instant::now() + Duration::from_millis(15));
        Ok(())
    }

    fn next_decode_deadline(&self) -> Option<Instant> { self.deadline }

    fn submit_due_frames(&mut self, now: Instant) -> Result<()> {
        assert!(self.deadline.take().unwrap() <= now);
        self.decoded = true;
        self.actions.push_back(UiAction::Quit);
        Ok(())
    }

    fn drain_decode_samples(&mut self) -> Vec<DecodeSample> {
        if self.finished.load(Ordering::Acquire) && std::mem::take(&mut self.decoded) {
            vec![DecodeSample { frame_id: 1, capture_ts_us: 10, decode_ms: 3.25, decoded_at: Instant::now() }]
        } else {
            vec![]
        }
    }

    fn poll_ui_action(&mut self) -> Option<UiAction> { self.actions.pop_front() }

    fn finish(&mut self) -> Result<()> {
        assert!(!self.finished.swap(true, Ordering::AcqRel));
        Ok(())
    }
}

fn state(height: u32) -> ControlMessage {
    ControlMessage::HostState {
        monitors: vec![MonitorInfo {
            index: 0, name: "Display".into(), width: height * 16 / 9, height, is_primary: true,
        }],
        active_monitor: 0,
        active_profile: VideoProfile::default(),
        capabilities: Capabilities { codecs: vec![Codec::H264, Codec::Hevc], latency_modes: true, ..Default::default() },
    }
}

#[tokio::test]
async fn session_preserves_negotiation_and_counts_a_sample_delivered_only_on_finish() {
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
        write_control(&mut tx, &state(1080)).await.unwrap();
        let (mut cursors, mut starts, mut changes) = (0, 0, 0);
        loop {
            match read_control(&mut rx).await.unwrap() {
                ControlMessage::SetCursorMode { embedded } => {
                    cursors += 1;
                    assert!(!embedded);
                    assert_eq!(starts, 0);
                }
                ControlMessage::StartStream { profile, .. } => {
                    starts += 1;
                    assert_eq!((profile.codec, profile.height), (Codec::Hevc, 1080));
                }
                ControlMessage::SetProfile { profile } => {
                    changes += 1;
                    assert_eq!(profile.codec, Codec::Hevc);
                    assert_eq!(profile.quality, Quality::High);
                    if changes == 1 {
                        assert_eq!(profile.height, 1080);
                        // These stats were sent before the host applied the change.
                        write_control(&mut tx, &ControlMessage::HostStats {
                            capture_us: 100, encode_us: 100, bitrate_kbps: 2000,
                            profile: VideoProfile::default(), encoder: None, selected_encoder: None,
                            bandwidth_limited: false,
                        }).await.unwrap();
                        write_control(&mut tx, &state(1440)).await.unwrap();
                    } else {
                        assert_eq!(profile.height, 1440);
                        let (packets, _) = packetize_frame(1, 10, Codec::Hevc, true, b"keyframe", 1000, &mut 1).unwrap();
                        for packet in packets { conn.send_datagram(packet.encode().unwrap()).unwrap(); }
                    }
                }
                ControlMessage::StopStream => break,
                _ => {}
            }
        }
        assert_eq!((starts, cursors, changes), (1, 1, 2));
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = Sink {
            actions: VecDeque::from([
                UiAction::SetControl(false), UiAction::SetControl(true),
                UiAction::ChangeProfile(ProfileChange::quality(Quality::High)),
            ]),
            ..Sink::default()
        };
        let opts = ClientOptions { preferred_codec: Some(Codec::Hevc), follow_host_resolution: true, ..Default::default() };
        let result = run_client_session(&ep, conn.clone(), Box::new(sink), opts).await.unwrap();
        assert!(result.user_closed);
        assert_eq!(result.frames_delivered, 1);
        assert_eq!(result.frames_decoded, 1);
        assert_eq!(result.decode_ms_median, Some(3.25));
        conn.closed().await;
    };
    tokio::time::timeout(Duration::from_secs(6), async { tokio::join!(server, client) }).await.unwrap();
}

#[tokio::test]
async fn negotiated_cursor_only_displays_current_monitor_positions_while_watching() {
    struct CursorSink {
        actions: VecDeque<UiAction>,
        next: VecDeque<UiAction>,
        positions: Vec<Option<RemoteCursorPosition>>,
    }

    impl VideoSink for CursorSink {
        fn supports_cursor_position(&self) -> bool { true }
        fn poll_ui_action(&mut self) -> Option<UiAction> { self.actions.pop_front() }
        fn push_encoded(&mut self, _: &CompletedFrame) -> Result<()> { unreachable!() }
        fn drain_decode_samples(&mut self) -> Vec<DecodeSample> { Vec::new() }
        fn set_remote_cursor_position(&mut self, point: Option<RemoteCursorPosition>) {
            self.positions.push(point);
        }
        fn set_remote_cursor_visible(&mut self, _: bool) {
            // The server uses visibility messages as barriers after each batch of positions.
            self.actions.push_back(self.next.pop_front().unwrap());
        }
        fn finish(&mut self) -> Result<()> {
            assert!(self.next.is_empty());
            assert_eq!(self.positions, vec![
                Some(RemoteCursorPosition { x: 100, y: 50, source_width: 1920, source_height: 1080 }),
                None, // outside the first screen
                None, // control on
                None, // control off
                None, // monitor switch
                Some(RemoteCursorPosition { x: 500, y: 2000, source_width: 1440, source_height: 2560 }),
                None, // pointer left that screen
            ]);
            Ok(())
        }
    }

    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        let ControlMessage::Hello { capabilities, .. } = read_control(&mut rx).await.unwrap() else { panic!() };
        assert!(capabilities.cursor_position);
        let mut reply = state(1080);
        if let ControlMessage::HostState { monitors, capabilities, .. } = &mut reply {
            capabilities.cursor_position = true;
            monitors.push(MonitorInfo { index: 1, name: "Portrait".into(), width: 1440, height: 2560, is_primary: false });
        }
        write_control(&mut tx, &reply).await.unwrap();
        let point = |monitor_index, position| ControlMessage::CursorPosition { monitor_index, position };
        let mut step = 0;
        loop {
            let messages = match read_control(&mut rx).await.unwrap() {
                ControlMessage::SetCursorMode { .. } => panic!("must not ask the capture pipeline to draw a cursor"),
                ControlMessage::SetControl { enabled: false } if step == 0 => vec![],
                ControlMessage::StartStream { monitor_index: -1, .. } if step == 1 => vec![
                    point(-1, Some((100, 50))),
                    point(-1, Some((1920, 0))),
                ],
                ControlMessage::SetControl { enabled: true } if step == 2 => vec![point(-1, Some((22, 36)))],
                ControlMessage::SetControl { enabled: false } if step == 3 => vec![point(1, Some((1, 1)))],
                ControlMessage::SetMonitor { monitor_index: 1 } if step == 4 => vec![
                    point(-1, Some((12, 34))), // stale position from the previous screen
                    point(1, Some((500, 2000))),
                    point(1, None),
                ],
                ControlMessage::StopStream if step == 5 => break,
                ControlMessage::Heartbeat { .. } | ControlMessage::RequestKeyframe => continue,
                msg => panic!("unexpected message at step {step}: {msg:?}"),
            };
            for msg in messages {
                write_control(&mut tx, &msg).await.unwrap();
            }
            if step > 0 {
                write_control(&mut tx, &ControlMessage::CursorVisible { visible: true }).await.unwrap();
            }
            step += 1;
        }
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = CursorSink {
            actions: VecDeque::from([UiAction::SetControl(false)]),
            next: VecDeque::from([UiAction::SetControl(true), UiAction::SetControl(false), UiAction::SetMonitor(1), UiAction::Quit]),
            positions: Vec::new(),
        };
        // Saved screen no longer connected. The host falls back to -1 (primary).
        let opts = ClientOptions { desired_monitor: 7, ..Default::default() };
        let result = run_client_session(&ep, conn.clone(), Box::new(sink), opts).await.unwrap();
        assert!(result.user_closed);
        conn.closed().await;
    };
    tokio::time::timeout(Duration::from_secs(6), async { tokio::join!(server, client) }).await.unwrap();
}

#[tokio::test]
async fn closing_while_the_host_has_not_replied_does_not_wait_for_quic_timeout() {
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (_tx, mut rx) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
        assert!(read_control(&mut rx).await.is_err());
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = Sink { actions: VecDeque::from([UiAction::Quit]), ..Default::default() };
        let finished = sink.finished.clone();
        let summary = run_client_session(&ep, conn.clone(), Box::new(sink), ClientOptions::default()).await.unwrap();
        assert!(summary.user_closed && finished.load(Ordering::Acquire));
        conn.closed().await;
    };
    tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(server, client) }).await.unwrap();
}

#[tokio::test]
async fn quit_during_handshake_does_not_start_a_stream() {
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
        write_control(&mut tx, &state(1080)).await.unwrap();
        assert!(read_control(&mut rx).await.is_err());
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = Sink { actions: VecDeque::from([UiAction::SetControl(true), UiAction::Quit]), ..Sink::default() };
        let finished = sink.finished.clone();
        let summary = run_client_session(&ep, conn.clone(), Box::new(sink), ClientOptions::default()).await.unwrap();
        assert!(summary.user_closed && finished.load(Ordering::Acquire));
        conn.closed().await;
    };
    tokio::time::timeout(Duration::from_secs(6), async { tokio::join!(server, client) }).await.unwrap();
}

// No video datagrams arrive. The heartbeat must still reach the playback window and
// closing a control stream must not lose the application's reason for closing QUIC.
async fn recovery_over_quic(failure: Option<stream_proto::VideoFailure>, cancel: bool) {
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let (notice, shown) = tokio::sync::oneshot::channel();
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
        write_control(&mut tx, &state(1080)).await.unwrap();
        loop {
            if let ControlMessage::Heartbeat { seq } = read_control(&mut rx).await.unwrap() {
                write_control(&mut tx, &ControlMessage::HeartbeatAck { seq, video_recovering: true }).await.unwrap();
                break;
            }
        }
        shown.await.unwrap();
        if cancel {
            while !matches!(read_control(&mut rx).await.unwrap(), ControlMessage::StopStream) {}
        }
        let reason = failure.map_or_else(|| stream_proto::host_ended_reason("disconnect"), |e| e.reason().to_vec());
        conn.close(0u32.into(), &reason);
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = Sink { on_recovery: Some(notice), cancel_on_recovery: cancel, ..Default::default() };
        let finished = sink.finished.clone();
        let result = run_client_session(&ep, conn.clone(), Box::new(sink), ClientOptions::default()).await;
        if cancel {
            assert!(result.unwrap().user_closed);
        } else if let Some(expected) = failure {
            assert_eq!(result.unwrap_err().downcast_ref::<stream_proto::VideoFailure>(), Some(&expected));
        } else {
            assert!(result.unwrap().host_ended);
        }
        assert!(finished.load(Ordering::Acquire));
        conn.closed().await;
    };
    tokio::time::timeout(Duration::from_secs(6), async { tokio::join!(server, client) }).await.unwrap();
}

#[tokio::test]
async fn recovery_is_visible_without_frames_and_preserves_the_reason() {
    use stream_proto::VideoFailure::{Restarting, Unavailable};
    for failure in [Some(Restarting), Some(Unavailable), None] {
        recovery_over_quic(failure, false).await;
    }
}

#[tokio::test]
async fn cancel_while_recovering_ends_the_session_locally() {
    recovery_over_quic(Some(stream_proto::VideoFailure::Restarting), true).await;
}

/// 主机报告码率很低、关键帧怎么也传不完的线路。
struct NarrowSink {
    /// 解出来还没上报的帧。开头就有的话，是先解出一帧再开始冻结
    decoded: Option<DecodeSample>,
    /// 画面降档以后依次做的操作
    actions: Arc<Mutex<VecDeque<UiAction>>>,
}

impl VideoSink for NarrowSink {
    fn supported_codecs(&self) -> Vec<Codec> { vec![Codec::Hevc, Codec::H264] }
    fn push_encoded(&mut self, f: &CompletedFrame) -> Result<()> {
        self.decoded = Some(DecodeSample { frame_id: f.frame_id, capture_ts_us: f.capture_ts_us, decode_ms: 1.0, decoded_at: Instant::now() });
        Ok(())
    }
    fn drain_decode_samples(&mut self) -> Vec<DecodeSample> { self.decoded.take().into_iter().collect() }
    fn poll_ui_action(&mut self) -> Option<UiAction> { self.actions.lock().unwrap().pop_front() }
}

fn stats(profile: VideoProfile, bitrate_kbps: u32) -> ControlMessage {
    ControlMessage::HostStats {
        capture_us: 100, encode_us: 100, bitrate_kbps, profile, encoder: None, selected_encoder: None, bandwidth_limited: false,
    }
}

/// 发一张只有前一半的关键帧。
fn half_keyframe(conn: &quinn::Connection, id: u32, seq: &mut u32) {
    let (shards, _) = packetize_frame(id, 10, Codec::Hevc, true, &[7; 20_000], 1000, seq).unwrap();
    for s in &shards[..shards.len() / 2] { conn.send_datagram(s.encode().unwrap()).unwrap(); }
}

/// 开流后一直传不完关键帧。`one_only` 时只发一张，之后的请求都不理。`action` 在第二张之后做。
/// 返回多久后降了分辨率。
async fn time_to_lower(one_only: bool, decoded_once: bool, action: Option<UiAction>, limit: Duration) -> Option<(Duration, u16)> {
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let actions: Arc<Mutex<VecDeque<UiAction>>> = Default::default();
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
        write_control(&mut tx, &state(2160)).await.unwrap();
        let (mut id, mut seq, mut started) = (0, 1, Instant::now());
        let lowered = async {
            loop {
                match read_control(&mut rx).await.unwrap() {
                    ControlMessage::StartStream { .. } => started = Instant::now(),
                    ControlMessage::RequestKeyframe if one_only => continue,
                    ControlMessage::RequestKeyframe => {}
                    ControlMessage::Heartbeat { seq } => {
                        write_control(&mut tx, &ControlMessage::HeartbeatAck { seq, video_recovering: false }).await.unwrap();
                        write_control(&mut tx, &stats(VideoProfile { height: 2160, codec: Codec::Hevc, ..Default::default() }, 3_000)).await.unwrap();
                        continue;
                    }
                    ControlMessage::SetProfile { profile } => return (started.elapsed(), profile.height),
                    _ => continue,
                }
                id += 1;
                half_keyframe(&conn, id, &mut seq);
                if id == 2 {
                    // 等这一张也记成失败再做
                    let (actions, action) = (actions.clone(), action.clone());
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        actions.lock().unwrap().extend(action);
                    });
                }
            }
        };
        let result = tokio::time::timeout(limit, lowered).await.ok();
        conn.close(0u32.into(), b"done");
        result
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let decoded = decoded_once.then(|| DecodeSample { frame_id: 0, capture_ts_us: 1, decode_ms: 1.0, decoded_at: Instant::now() });
        let sink = NarrowSink { decoded, actions: actions.clone() };
        let opts = ClientOptions { desired_profile: VideoProfile { height: 2160, ..Default::default() }, ..Default::default() };
        let _ = run_client_session(&ep, conn, Box::new(sink), opts).await;
    };
    tokio::join!(server, client).0
}

/// 首次连接就黑屏时最需要降分辨率：没解出过画面也要从开始等的时候算停了多久。
#[tokio::test(flavor = "multi_thread")]
async fn keyframes_that_never_fit_lower_the_resolution_even_before_the_first_picture() {
    let limit = Duration::from_secs(8);
    let (never, once) = tokio::join!(time_to_lower(false, false, None, limit), time_to_lower(false, true, None, limit));
    for (name, got) in [("从没出过画面", never), ("出过一帧", once)] {
        let (after, height) = got.unwrap_or_else(|| panic!("{name}：没有降档"));
        println!("{name}: {after:?}");
        assert_eq!(height, 1440, "{name}");
        assert!(after >= Duration::from_millis(900), "{name}：{after:?} 太早");
    }
}

/// 低延迟和均衡互换时主机不重建编码器，画面照旧，不能耽误降分辨率。
#[tokio::test(flavor = "multi_thread")]
async fn switching_to_balanced_does_not_delay_lowering() {
    let action = UiAction::SetLatencyMode(stream_proto::LatencyMode::Balanced);
    let (after, height) = time_to_lower(false, true, Some(action), Duration::from_secs(8)).await.expect("没有降档");
    assert_eq!(height, 1440);
    println!("{after:?}");
    assert!(after < Duration::from_millis(2500), "{after:?} 太晚");
}

/// 关掉自动降分辨率后，画面再怎么卡也保持用户选的。
#[tokio::test(flavor = "multi_thread")]
async fn the_resolution_stays_when_lowering_is_turned_off() {
    let action = UiAction::SetAutoResolution(false);
    assert_eq!(time_to_lower(false, true, Some(action), Duration::from_secs(5)).await, None);
}

/// 已经临时降了档才关掉：马上回到用户要的分辨率，并记住。
#[tokio::test(flavor = "multi_thread")]
async fn turning_off_automatic_lowering_restores_the_resolution() {
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let actions: Arc<Mutex<VecDeque<UiAction>>> = Default::default();
    let saved: Arc<Mutex<Vec<(u16, bool)>>> = Default::default();
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
        write_control(&mut tx, &state(2160)).await.unwrap();
        let (mut id, mut seq) = (0, 1);
        let mut heights = Vec::new();
        let mut profile = VideoProfile { height: 2160, codec: Codec::Hevc, ..Default::default() };
        let mut restored: Option<Instant> = None;
        // 恢复后线路还是不行，也不能再降
        while restored.is_none_or(|t| t.elapsed() < Duration::from_secs(4)) {
            match read_control(&mut rx).await.unwrap() {
                ControlMessage::StartStream { .. } | ControlMessage::RequestKeyframe => {
                    id += 1;
                    half_keyframe(&conn, id, &mut seq);
                }
                ControlMessage::SetProfile { profile: p } => {
                    heights.push(p.height);
                    profile = p;
                    if heights.len() == 1 {
                        actions.lock().unwrap().push_back(UiAction::SetAutoResolution(false));
                    } else {
                        restored.get_or_insert_with(Instant::now);
                    }
                }
                ControlMessage::Heartbeat { seq } => {
                    write_control(&mut tx, &ControlMessage::HeartbeatAck { seq, video_recovering: false }).await.unwrap();
                    write_control(&mut tx, &stats(profile, 3_000)).await.unwrap();
                }
                _ => {}
            }
        }
        conn.close(0u32.into(), b"done");
        heights
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = NarrowSink { decoded: None, actions: actions.clone() };
        let saved = saved.clone();
        let opts = ClientOptions {
            desired_profile: VideoProfile { height: 2160, ..Default::default() },
            on_user_settings: Some(stream_client::UserSettingsCallback(Arc::new(move |s| {
                saved.lock().unwrap().push((s.height, s.auto_resolution))
            }))),
            ..Default::default()
        };
        let _ = run_client_session(&ep, conn, Box::new(sink), opts).await;
    };
    let (heights, ()) = tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(server, client) }).await.unwrap();
    assert_eq!(heights, [1440, 2160]);
    assert_eq!(*saved.lock().unwrap(), [(2160, false)]);
}

/// 降档后线路够用了一阵子才改帧率：码率要求变了，要重新等，不能接着之前的时间马上升分辨率。
#[tokio::test(flavor = "multi_thread")]
async fn changing_the_frame_rate_restarts_the_wait_for_a_higher_resolution() {
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let actions: Arc<Mutex<VecDeque<UiAction>>> = Default::default();
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
        write_control(&mut tx, &state(2160)).await.unwrap();
        let (mut id, mut seq) = (0, 1);
        let mut profile = VideoProfile { height: 2160, fps: 60, codec: Codec::Hevc, ..Default::default() };
        let (mut lowered, mut changed): (Option<Instant>, Option<Instant>) = (None, None);
        let mut asked = false;
        let after = loop {
            match read_control(&mut rx).await.unwrap() {
                ControlMessage::StartStream { .. } | ControlMessage::RequestKeyframe if lowered.is_none() => {
                    id += 1;
                    half_keyframe(&conn, id, &mut seq);
                }
                ControlMessage::SetProfile { profile: p } => {
                    match p.height {
                        1440 if p.fps == 60 => lowered = Some(Instant::now()),
                        1440 => changed = Some(Instant::now()),
                        _ => break changed.expect("还没改帧率就升回去了").elapsed(),
                    }
                    profile = p;
                    id += 1;
                    let (shards, _) = packetize_frame(id, 10, Codec::Hevc, true, b"keyframe", 1000, &mut seq).unwrap();
                    for s in shards { conn.send_datagram(s.encode().unwrap()).unwrap(); }
                }
                ControlMessage::Heartbeat { seq } => {
                    write_control(&mut tx, &ControlMessage::HeartbeatAck { seq, video_recovering: false }).await.unwrap();
                    let kbps = if lowered.is_some() { profile.target_bitrate_kbps(None) } else { 3_000 };
                    write_control(&mut tx, &stats(profile, kbps)).await.unwrap();
                    if !asked && lowered.is_some_and(|t| t.elapsed() >= Duration::from_secs(8)) {
                        asked = true;
                        actions.lock().unwrap().push_back(UiAction::ChangeProfile(ProfileChange::fps(30)));
                    }
                }
                _ => {}
            }
        };
        conn.close(0u32.into(), b"done");
        after
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = NarrowSink { decoded: None, actions: actions.clone() };
        let opts = ClientOptions { desired_profile: VideoProfile { height: 2160, fps: 60, codec: Codec::Hevc, ..Default::default() }, ..Default::default() };
        let _ = run_client_session(&ep, conn, Box::new(sink), opts).await;
    };
    let (after, ()) = tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(server, client) }).await.expect("没有升回用户要的分辨率");
    assert!(after >= Duration::from_secs(9), "改帧率后 {after:?} 就升了");
}

/// 同一张关键帧迟迟收不齐，请求了好几次也只算一张。
#[tokio::test(flavor = "multi_thread")]
async fn one_incomplete_keyframe_is_not_enough_to_lower_the_resolution() {
    assert_eq!(time_to_lower(true, true, None, Duration::from_secs(4)).await, None);
}

/// 用户自己换了档位，旧档位上失败的关键帧和停住的时间都不算：新档位也传不完时才再降。
/// `action` 要把 2160p 换成 1080p。
async fn changing_the_resolution_starts_over(action: UiAction) {
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let actions: Arc<Mutex<VecDeque<UiAction>>> = Default::default();
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
        write_control(&mut tx, &state(1080)).await.unwrap();
        let (mut id, mut seq) = (0, 1);
        let mut profile = VideoProfile { height: 2160, codec: Codec::Hevc, ..Default::default() };
        let mut changed: Option<Instant> = None;
        // 换档后先断流两秒，再接着发收不齐的关键帧
        let quiet = Duration::from_secs(2);
        loop {
            match read_control(&mut rx).await.unwrap() {
                ControlMessage::StartStream { .. } | ControlMessage::RequestKeyframe
                    if changed.is_none_or(|t| t.elapsed() >= quiet) =>
                {
                    id += 1;
                    half_keyframe(&conn, id, &mut seq);
                    if id == 2 {
                        actions.lock().unwrap().push_back(action.clone());
                    }
                }
                ControlMessage::SetProfile { profile: p } => match changed {
                    None => {
                        assert_eq!(p.height, 1080, "还没轮到用户的操作就自动降档了");
                        (changed, profile) = (Some(Instant::now()), p);
                    }
                    Some(t) => {
                        assert!(t.elapsed() >= quiet, "新档位还没收到画面就又降了：{:?}", t.elapsed());
                        assert_eq!(p.height, 720);
                        break;
                    }
                },
                ControlMessage::Heartbeat { seq } => {
                    write_control(&mut tx, &ControlMessage::HeartbeatAck { seq, video_recovering: false }).await.unwrap();
                    write_control(&mut tx, &stats(profile, 3_000)).await.unwrap();
                }
                _ => {}
            }
        }
        conn.close(0u32.into(), b"done");
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = NarrowSink { decoded: None, actions: actions.clone() };
        let opts = ClientOptions { desired_profile: VideoProfile { height: 2160, ..Default::default() }, ..Default::default() };
        let _ = run_client_session(&ep, conn, Box::new(sink), opts).await;
    };
    tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(server, client) }).await.expect("新档位也传不完时没有再降");
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_before_picking_a_resolution_do_not_lower_it_again() {
    changing_the_resolution_starts_over(UiAction::ChangeProfile(ProfileChange::height(1080))).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_before_following_the_host_do_not_lower_it_again() {
    changing_the_resolution_starts_over(UiAction::SetFollowHostResolution(true)).await;
}

/// 换屏幕、帧率、编码等都会让主机重新开始画面：旧画面上失败的关键帧不算，但仍记得用户要的分辨率。
/// `action` 为 `None` 时是主机自己插拔了显示器。
async fn restarting_the_picture_forgets_old_failures(name: &str, action: Option<UiAction>) {
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let actions: Arc<Mutex<VecDeque<UiAction>>> = Default::default();
    let saved: Arc<Mutex<Vec<u16>>> = Default::default();
    let hello = || {
        let ControlMessage::HostState { monitors, active_monitor, active_profile, mut capabilities } = state(2160) else { unreachable!() };
        let mut second = monitors[0].clone();
        (second.index, second.is_primary) = (1, false);
        capabilities.encoders = vec![stream_proto::EncoderOption { id: "x".into(), label: "x".into(), codecs: vec![Codec::H264, Codec::Hevc] }];
        ControlMessage::HostState { monitors: vec![monitors[0].clone(), second], active_monitor, active_profile, capabilities }
    };
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
        write_control(&mut tx, &hello()).await.unwrap();
        let (mut id, mut seq) = (0, 1);
        let mut profile = VideoProfile { height: 2160, codec: Codec::Hevc, ..Default::default() };
        let mut switched: Option<Instant> = None;
        // 换完先断流两秒，再接着发收不齐的关键帧
        let quiet = Duration::from_secs(2);
        while saved.lock().unwrap().last() != Some(&2160) || profile.height == 2160 {
            match read_control(&mut rx).await.unwrap() {
                ControlMessage::StartStream { .. } | ControlMessage::RequestKeyframe
                    if switched.is_none_or(|t| t.elapsed() >= quiet) =>
                {
                    id += 1;
                    half_keyframe(&conn, id, &mut seq);
                    if id == 2 {
                        switched = Some(Instant::now());
                        match &action {
                            Some(action) => actions.lock().unwrap().push_back(action.clone()),
                            None => write_control(&mut tx, &hello()).await.unwrap(),
                        }
                    }
                }
                ControlMessage::SetProfile { profile: p } => {
                    if p.height != profile.height {
                        let after = switched.expect("还没轮到换就自动降档了").elapsed();
                        assert!(after >= quiet, "{name}：还没收到新画面就降了档（{after:?}）");
                        assert_eq!(p.height, 1440, "{name}");
                        // 降档后再改画质，保存的仍应是用户要的分辨率
                        saved.lock().unwrap().clear();
                        let quality = if p.quality == Quality::High { Quality::Standard } else { Quality::High };
                        actions.lock().unwrap().push_back(UiAction::ChangeProfile(ProfileChange::quality(quality)));
                    }
                    profile = p;
                }
                ControlMessage::Heartbeat { seq } => {
                    write_control(&mut tx, &ControlMessage::HeartbeatAck { seq, video_recovering: false }).await.unwrap();
                    write_control(&mut tx, &stats(profile, 3_000)).await.unwrap();
                }
                _ => {}
            }
        }
        conn.close(0u32.into(), b"done");
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = NarrowSink { decoded: None, actions: actions.clone() };
        let saved = saved.clone();
        let opts = ClientOptions {
            desired_profile: VideoProfile { height: 2160, codec: Codec::Hevc, ..Default::default() },
            on_user_settings: Some(stream_client::UserSettingsCallback(Arc::new(move |s| saved.lock().unwrap().push(s.height)))),
            ..Default::default()
        };
        let _ = run_client_session(&ep, conn, Box::new(sink), opts).await;
    };
    tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(server, client) })
        .await.unwrap_or_else(|_| panic!("{name}：没有再降档，或忘了用户要的分辨率"));
}

#[tokio::test(flavor = "multi_thread")]
async fn anything_that_restarts_the_picture_forgets_old_failures() {
    let run = restarting_the_picture_forgets_old_failures;
    tokio::join!(
        run("换屏幕", Some(UiAction::SetMonitor(1))),
        run("改帧率", Some(UiAction::ChangeProfile(ProfileChange::fps(30)))),
        run("改画质", Some(UiAction::ChangeProfile(ProfileChange::quality(Quality::High)))),
        run("换编码", Some(UiAction::SetCodec(Codec::H264))),
        run("换编码器", Some(UiAction::SetEncoder(Some("x".into())))),
        run("流畅模式", Some(UiAction::SetLatencyMode(stream_proto::LatencyMode::Smooth))),
        run("插拔显示器", None),
    );
}

/// 自动降档后的第一批帧就要带着新的高度交给播放端，不能等 HUD 刷新。
#[tokio::test(flavor = "multi_thread")]
async fn the_player_knows_the_new_height_before_the_first_frame() {
    struct HeightSink {
        inner: NarrowSink,
        height: u16,
        seen: Arc<Mutex<Vec<u16>>>,
    }
    impl VideoSink for HeightSink {
        fn supported_codecs(&self) -> Vec<Codec> { self.inner.supported_codecs() }
        fn set_video_height(&mut self, height: u16) { self.height = height; }
        fn push_encoded(&mut self, _: &CompletedFrame) -> Result<()> { self.seen.lock().unwrap().push(self.height); Ok(()) }
        fn drain_decode_samples(&mut self) -> Vec<DecodeSample> { Vec::new() }
    }
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let seen: Arc<Mutex<Vec<u16>>> = Default::default();
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
        write_control(&mut tx, &state(2160)).await.unwrap();
        let (mut id, mut seq) = (0, 1);
        while seen.lock().unwrap().is_empty() {
            match read_control(&mut rx).await.unwrap() {
                ControlMessage::StartStream { .. } | ControlMessage::RequestKeyframe => {
                    id += 1;
                    half_keyframe(&conn, id, &mut seq);
                }
                ControlMessage::SetProfile { .. } => {
                    id += 1;
                    let (shards, _) = packetize_frame(id, 10, Codec::Hevc, true, b"keyframe", 1000, &mut seq).unwrap();
                    for s in shards { conn.send_datagram(s.encode().unwrap()).unwrap(); }
                }
                ControlMessage::Heartbeat { seq } => {
                    write_control(&mut tx, &ControlMessage::HeartbeatAck { seq, video_recovering: false }).await.unwrap();
                    let profile = VideoProfile { height: 2160, codec: Codec::Hevc, ..Default::default() };
                    write_control(&mut tx, &stats(profile, 3_000)).await.unwrap();
                }
                _ => {}
            }
        }
        conn.close(0u32.into(), b"done");
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = HeightSink { inner: NarrowSink { decoded: None, actions: Default::default() }, height: 0, seen: seen.clone() };
        let opts = ClientOptions { desired_profile: VideoProfile { height: 2160, ..Default::default() }, ..Default::default() };
        let _ = run_client_session(&ep, conn, Box::new(sink), opts).await;
    };
    tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(server, client) }).await.unwrap();
    assert_eq!(seen.lock().unwrap()[0], 1440);
}

/// 临时降档后，用户选的正好是降到的那一档：要记住，也不能再自动升回去。
#[tokio::test(flavor = "multi_thread")]
async fn picking_the_lowered_resolution_keeps_it() {
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let actions: Arc<Mutex<VecDeque<UiAction>>> = Default::default();
    let saved: Arc<Mutex<Vec<(u16, i32)>>> = Default::default();
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
        write_control(&mut tx, &state(2160)).await.unwrap();
        let (mut id, mut seq) = (0, 1);
        let mut profile = VideoProfile { height: 2160, codec: Codec::Hevc, ..Default::default() };
        let mut heights = Vec::new();
        let mut good_since: Option<Instant> = None;
        // 降档后线路恢复，码率用满；不干预的话 10 秒后会升回去
        while good_since.is_none_or(|t| t.elapsed() < Duration::from_secs(13)) {
            match read_control(&mut rx).await.unwrap() {
                ControlMessage::StartStream { .. } | ControlMessage::RequestKeyframe if good_since.is_none() => {
                    id += 1;
                    half_keyframe(&conn, id, &mut seq);
                }
                ControlMessage::SetProfile { profile: p } => {
                    heights.push(p.height);
                    profile = p;
                    good_since.get_or_insert_with(Instant::now);
                    if heights.len() == 1 {
                        actions.lock().unwrap().extend([
                            UiAction::ChangeProfile(ProfileChange::height(1440)), UiAction::SetAudioOffset(5),
                        ]);
                    }
                    id += 1;
                    let (shards, _) = packetize_frame(id, 10, Codec::Hevc, true, b"keyframe", 1000, &mut seq).unwrap();
                    for s in shards { conn.send_datagram(s.encode().unwrap()).unwrap(); }
                }
                ControlMessage::Heartbeat { seq } => {
                    write_control(&mut tx, &ControlMessage::HeartbeatAck { seq, video_recovering: false }).await.unwrap();
                    let kbps = if good_since.is_some() { profile.target_bitrate_kbps(None) } else { 3_000 };
                    write_control(&mut tx, &stats(profile, kbps)).await.unwrap();
                }
                _ => {}
            }
        }
        conn.close(0u32.into(), b"done");
        heights
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = NarrowSink { decoded: None, actions: actions.clone() };
        let saved = saved.clone();
        let opts = ClientOptions {
            desired_profile: VideoProfile { height: 2160, ..Default::default() },
            on_user_settings: Some(stream_client::UserSettingsCallback(Arc::new(move |s| saved.lock().unwrap().push((s.height, s.audio_offset_ms))))),
            ..Default::default()
        };
        let _ = run_client_session(&ep, conn, Box::new(sink), opts).await;
    };
    let (heights, ()) = tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(server, client) }).await.unwrap();
    assert_eq!(heights, [1440], "选了 1440p 就不该再升回去");
    assert_eq!(*saved.lock().unwrap(), [(1440, 0), (1440, 5)]);
}

/// 主机和旧版上限临时调低的分辨率、帧率，不能跟着别的改动存成用户设置。
#[tokio::test(flavor = "multi_thread")]
async fn temporarily_lowered_values_are_not_saved_as_user_settings() {
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let actions: Arc<Mutex<VecDeque<UiAction>>> = Default::default();
    let saved: Arc<Mutex<Vec<(u16, u8)>>> = Default::default();
    let lowered = VideoProfile { height: 720, fps: 30, codec: Codec::Hevc, ..Default::default() };
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Hello { .. }));
        write_control(&mut tx, &state(2160)).await.unwrap();
        let (mut beats, mut changes) = (0, 0);
        while changes < 2 {
            match read_control(&mut rx).await.unwrap() {
                ControlMessage::Heartbeat { seq } => {
                    write_control(&mut tx, &ControlMessage::HeartbeatAck { seq, video_recovering: false }).await.unwrap();
                    write_control(&mut tx, &stats(lowered, 3_000)).await.unwrap();
                    beats += 1;
                    if beats == 2 {
                        actions.lock().unwrap().extend([
                            UiAction::ChangeProfile(ProfileChange::quality(Quality::High)),
                            UiAction::ChangeProfile(ProfileChange::quality(Quality::Standard)),
                        ]);
                    }
                }
                ControlMessage::SetProfile { .. } => changes += 1,
                _ => {}
            }
        }
        conn.close(0u32.into(), b"done");
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = NarrowSink { decoded: None, actions: actions.clone() };
        let saved = saved.clone();
        let opts = ClientOptions {
            desired_profile: VideoProfile { height: 2160, fps: 60, ..Default::default() },
            on_user_settings: Some(stream_client::UserSettingsCallback(Arc::new(move |s| {
                saved.lock().unwrap().push((s.height, s.fps))
            }))),
            ..Default::default()
        };
        let _ = run_client_session(&ep, conn, Box::new(sink), opts).await;
    };
    tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(server, client) }).await.unwrap();
    assert_eq!(*saved.lock().unwrap(), [(2160, 60), (2160, 60)]);
}

#[tokio::test]
async fn summary_counts_loop_stalls() {
    struct SlowSink(u8);
    impl VideoSink for SlowSink {
        fn push_encoded(&mut self, _: &CompletedFrame) -> Result<()> { Ok(()) }
        fn drain_decode_samples(&mut self) -> Vec<DecodeSample> { vec![] }
        // 会话循环里的回调卡一次
        fn poll_audio(&mut self) {
            if std::mem::take(&mut self.0) > 0 { std::thread::sleep(Duration::from_millis(150)); }
        }
    }
    let host = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let server = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        read_control(&mut rx).await.unwrap();
        write_control(&mut tx, &state(1080)).await.unwrap();
        while !matches!(read_control(&mut rx).await.unwrap(), ControlMessage::Heartbeat { seq: 2 }) {}
        conn.close(0u32.into(), b"done");
    };
    let client = async {
        let (ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        run_client_session(&ep, conn, Box::new(SlowSink(1)), ClientOptions::default()).await
    };
    let (_, summary) = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(server, client) }).await.unwrap();
    assert!(summary.unwrap().loop_blocked >= 1);
}
