use super::*;

fn open(name: &str) -> WinSessionHandle {
    WinSessionHandle::open(name, false, false, SessionStage::Ended { reason: String::new() }, None).unwrap()
}

#[test]
fn simultaneous_windows_route_messages_and_close_independently() {
    let other = std::thread::spawn(|| open("B"));
    let a = open("A");
    let b = other.join().unwrap();
    let (ha, hb) = (a.shared.hwnd(), b.shared.hwnd());
    assert_ne!(ha, hb);
    assert!(Arc::ptr_eq(&keyboard_target(ha).unwrap(), &a.shared));
    assert!(Arc::ptr_eq(&keyboard_target(hb).unwrap(), &b.shared));
    assert!(keyboard_target(null_mut()).is_none());

    // 消息只投给测试窗口，不向系统注入按键或移动鼠标。
    a.shared.pressed.lock().insert(0xe0);
    b.shared.pressed.lock().insert(0xe1);
    a.shared.handle_hover.store(true, Ordering::Relaxed);
    b.shared.handle_hover.store(true, Ordering::Relaxed);
    unsafe {
        SendMessageW(ha, WM_KILLFOCUS, 0, 0);
        SendMessageW(a.shared.handle_hwnd(), WM_MOUSELEAVE, 0, 0);
        SendMessageW(hb, WM_APP_HOTKEY, HOTKEY_CONTROL, 0);
        SendMessageW(ha, WM_CLOSE, 0, 0);
    }
    assert!(a.shared.pressed.lock().is_empty());
    assert!(b.shared.pressed.lock().contains(&0xe1));
    assert!(!a.shared.handle_hover.load(Ordering::Relaxed));
    assert!(b.shared.handle_hover.load(Ordering::Relaxed));
    assert_eq!(a.poll_event(), Some(SessionWindowEvent::CancelOrClose));
    assert_eq!(b.poll_event(), None);
    assert_eq!(a.shared.actions.lock().pop_front(), Some(UiAction::Quit));
    assert_eq!(b.shared.actions.lock().pop_front(), Some(UiAction::SetControl(true)));

    a.close();
    assert!(keyboard_target(ha).is_none());
    assert!(Arc::ptr_eq(&keyboard_target(hb).unwrap(), &b.shared));
    let c = open("C");
    unsafe { SendMessageW(hb, WM_APP_HOTKEY, HOTKEY_QUIT, 0) };
    assert_eq!(b.poll_event(), Some(SessionWindowEvent::CancelOrClose));
    b.close();
    assert_eq!(c.poll_event(), None);
    assert!(Arc::ptr_eq(&keyboard_target(c.shared.hwnd()).unwrap(), &c.shared));
    drop(c);
    let again = open("A");
    assert!(Arc::ptr_eq(&keyboard_target(again.shared.hwnd()).unwrap(), &again.shared));
}

// 两个独立的 QUIC 端口模拟两台主机。只传测试图，关闭声音和控制。
fn start_stream(
    window: &WinSessionHandle,
    codec: Codec,
) -> tokio::task::JoinHandle<stream_client::ClientSessionSummary> {
    use stream_client::{ClientOptions, run_client_session};
    use stream_host::{CaptureSource, HostSessionConfig, run_host_session};
    use stream_proto::{LanServer, connect_lan};

    let sink = window.attach_sink().unwrap();
    tokio::spawn(async move {
        let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let host = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let cfg = HostSessionConfig { source: CaptureSource::Test, ..Default::default() };
            run_host_session(conn, Arc::new(crate::WinPipelineFactory), cfg).await
        });
        let (ep, conn) = connect_lan(addr).await.unwrap();
        let opts = ClientOptions {
            desired_profile: VideoProfile { height: 720, fps: 30, codec, ..Default::default() },
            preferred_codec: Some(codec),
            ..Default::default()
        };
        let summary = run_client_session(conn.clone(), Box::new(sink), opts).await.unwrap();
        conn.close(0u32.into(), b"done");
        ep.wait_idle().await;
        host.await.unwrap().unwrap();
        summary
    })
}

async fn wait_for_video(window: &WinSessionHandle, codec: Codec, min_secs: u64) {
    loop {
        if window
            .shared
            .hud
            .lock()
            .as_ref()
            .is_some_and(|hud| hud.elapsed_secs >= min_secs && hud.fps > 0.0 && hud.active_profile.codec == codec)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "需要同时支持两路硬件编解码（H.264 和 HEVC）"]
async fn dual_stream_keeps_decoding_after_first_window_closes() {
    crate::init_gstreamer(&crate::test_plugin_dir()).unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        let a = open("H.264");
        let b = open("HEVC");
        let first = start_stream(&a, Codec::H264);
        let second = start_stream(&b, Codec::Hevc);
        tokio::join!(wait_for_video(&a, Codec::H264, 1), wait_for_video(&b, Codec::Hevc, 1));
        unsafe { SendMessageW(a.shared.hwnd(), WM_CLOSE, 0, 0) };
        let first = first.await.unwrap();
        assert!(first.user_closed && first.frames_decoded > 0);
        a.close();

        let elapsed = b.shared.hud.lock().as_ref().unwrap().elapsed_secs;
        wait_for_video(&b, Codec::Hevc, elapsed + 2).await;
        assert_eq!(b.poll_event(), None);
        unsafe { SendMessageW(b.shared.hwnd(), WM_CLOSE, 0, 0) };
        let second = second.await.unwrap();
        assert!(second.user_closed && second.frames_decoded > 0);
        b.close();
        eprintln!("decoded frames: H.264={} HEVC={}", first.frames_decoded, second.frames_decoded);
    })
    .await
    .unwrap();
}
