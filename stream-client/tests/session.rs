//! Loopback protocol tests. No screen, hardware or network services are needed.
use std::{
    collections::VecDeque,
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant},
};
use anyhow::Result;
use stream_client::{ClientOptions, DecodeSample, UiAction, VideoSink, run_client_session};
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
        let (_ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = Sink {
            actions: VecDeque::from([
                UiAction::SetControl(false), UiAction::SetControl(true),
                UiAction::SetProfile(VideoProfile { height: 1080, quality: Quality::High, codec: Codec::H264, ..Default::default() }),
            ]),
            ..Sink::default()
        };
        let opts = ClientOptions { preferred_codec: Some(Codec::Hevc), follow_host_resolution: true, ..Default::default() };
        let result = run_client_session(conn.clone(), Box::new(sink), opts).await.unwrap();
        assert!(result.user_closed);
        assert_eq!(result.frames_delivered, 1);
        assert_eq!(result.frames_decoded, 1);
        assert_eq!(result.decode_ms_median, Some(3.25));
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
        let (_ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = Sink { actions: VecDeque::from([UiAction::Quit]), ..Default::default() };
        let finished = sink.finished.clone();
        let summary = run_client_session(conn.clone(), Box::new(sink), ClientOptions::default()).await.unwrap();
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
        let (_ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = Sink { actions: VecDeque::from([UiAction::SetControl(true), UiAction::Quit]), ..Sink::default() };
        let finished = sink.finished.clone();
        let summary = run_client_session(conn.clone(), Box::new(sink), ClientOptions::default()).await.unwrap();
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
        let (_ep, conn) = connect_lan(host.local_addr()).await.unwrap();
        let sink = Sink { on_recovery: Some(notice), cancel_on_recovery: cancel, ..Default::default() };
        let finished = sink.finished.clone();
        let result = run_client_session(conn.clone(), Box::new(sink), ClientOptions::default()).await;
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
