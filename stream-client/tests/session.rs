//! Loopback protocol tests. No screen, hardware or network services are needed.
use std::{
    collections::VecDeque,
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant},
};
use anyhow::Result;
use stream_client::{ClientOptions, DecodeSample, RemoteCursorPosition, UiAction, VideoSink, run_client_session};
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
        capabilities: Capabilities { codecs: vec![Codec::H264, Codec::Hevc], ..Default::default() },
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
                UiAction::SetProfile(VideoProfile { height: 1080, quality: Quality::High, codec: Codec::H264, ..Default::default() }),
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
