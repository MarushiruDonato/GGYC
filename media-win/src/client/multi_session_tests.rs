use super::*;
use super::mouse_grab::os::MOUSE;
use stream_proto::VideoProfile;

/// 开真实窗口的测试要先拿这把锁，逐个执行：它们共用全局的键盘钩子和系统焦点，
/// 并行跑可能互相触发 WM_KILLFOCUS，清掉对方的按键状态。
pub(super) static WINDOW_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn open(name: &str) -> WinSessionHandle {
    WinSessionHandle::open(name, false, false, SessionStage::Ended { reason: String::new() }, None).unwrap()
}

/// 窗口线程当前激活的窗口和键盘焦点。只看窗口自己的线程，不受用户同时操作别的程序影响。
fn active_and_focus(hwnd: HWND) -> (HWND, HWND) {
    unsafe {
        let mut info: GUITHREADINFO = std::mem::zeroed();
        info.cbSize = size_of::<GUITHREADINFO>() as u32;
        assert_ne!(GetGUIThreadInfo(GetWindowThreadProcessId(hwnd, null_mut()), &mut info), 0);
        (info.hwndActive, info.hwndFocus)
    }
}

#[test]
fn simultaneous_windows_route_messages_and_close_independently() {
    let _serial = WINDOW_TESTS.blocking_lock();
    let other = std::thread::spawn(|| open("B"));
    let a = open("A");
    let b = other.join().unwrap();
    let (ha, hb) = (a.shared.hwnd(), b.shared.hwnd());
    assert_ne!(ha, hb);
    // 隐藏的测试窗口不能激活，否则会抢走用户焦点，还会收到真实的 WM_KILLFOCUS。
    assert_eq!(active_and_focus(ha), (null_mut(), null_mut()));
    assert_eq!(active_and_focus(hb), (null_mut(), null_mut()));
    assert!(Arc::ptr_eq(&keyboard_target(ha).unwrap(), &a.shared));
    assert!(Arc::ptr_eq(&keyboard_target(hb).unwrap(), &b.shared));
    assert!(keyboard_target(null_mut()).is_none());

    // 消息只投给测试窗口，不向系统注入按键或移动鼠标。
    a.shared.keyboard.lock().modifiers.insert(HID_LCTRL);
    b.shared.keyboard.lock().modifiers.insert(HID_LSHIFT);
    a.shared.handle_hover.store(true, Ordering::Relaxed);
    b.shared.handle_hover.store(true, Ordering::Relaxed);
    unsafe {
        SendMessageW(ha, WM_KILLFOCUS, 0, 0);
        SendMessageW(a.shared.handle_hwnd(), WM_MOUSELEAVE, 0, 0);
        SendMessageW(hb, WM_APP_HOTKEY, HOTKEY_CONTROL, 0);
        SendMessageW(ha, WM_CLOSE, 0, 0);
    }
    assert!(a.shared.keyboard.lock().modifiers.is_empty());
    assert!(b.shared.keyboard.lock().modifiers.contains(&HID_LSHIFT));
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

/// 窗口线程上捕获着鼠标的窗口。
fn captured(hwnd: HWND) -> HWND {
    unsafe {
        let mut info: GUITHREADINFO = std::mem::zeroed();
        info.cbSize = size_of::<GUITHREADINFO>() as u32;
        assert_ne!(GetGUIThreadInfo(GetWindowThreadProcessId(hwnd, null_mut()), &mut info), 0);
        info.hwndCapture
    }
}

#[test]
fn mouse_capture_is_released_even_if_control_or_video_stops_while_holding() {
    let _serial = WINDOW_TESTS.blocking_lock();
    let a = open("A");
    let hwnd = a.shared.hwnd();
    let at = 300 | (300 << 16);
    let press = |msg, buttons| unsafe { SendMessageW(hwnd, msg, buttons, at) };
    let start = || {
        a.set_stage(SessionStage::Streaming);
        a.shared.set_control(true);
        press(WM_LBUTTONDOWN, 0x01);
        assert_eq!(captured(hwnd), hwnd);
    };

    start();
    a.shared.set_control(false);
    press(WM_LBUTTONUP, 0);
    assert_eq!(captured(hwnd), null_mut(), "控制被关掉");

    start();
    a.set_stage(SessionStage::Recovering { detail: "" });
    press(WM_LBUTTONUP, 0);
    assert_eq!(captured(hwnd), null_mut(), "画面进入恢复");

    // 还按着别的键时继续捕获
    start();
    press(WM_RBUTTONDOWN, 0x03);
    a.shared.set_control(false);
    press(WM_LBUTTONUP, 0x02);
    assert_eq!(captured(hwnd), hwnd);
    press(WM_RBUTTONUP, 0);
    assert_eq!(captured(hwnd), null_mut());
}

/// 拖动时画面中断，松手的位置正好是进度页的“取消”，不能把会话关掉。
#[test]
fn progress_buttons_only_react_to_a_press_that_started_on_them() {
    let _serial = WINDOW_TESTS.blocking_lock();
    let a = open("A");
    let hwnd = a.shared.hwnd();
    let press = |msg, buttons, at: isize| unsafe { SendMessageW(hwnd, msg, buttons, at) };
    let (on, off) = (300 | (300 << 16), 5 | (300 << 16));
    let cancelled = || {
        a.poll_event();
        a.shared.actions.lock().drain(..).any(|act| act == UiAction::Quit)
    };
    let interrupt = || {
        a.set_stage(SessionStage::Recovering { detail: "" });
        // 隐藏的窗口不重画，按钮位置自己放
        let rect = RECT { left: 100, top: 100, right: 400, bottom: 400 };
        *a.shared.main_hits.lock() = vec![HitRect { rect, kind: MainButtonKind::Cancel }];
    };

    for control in [true, false] {
        a.set_stage(SessionStage::Streaming);
        a.shared.set_control(control);
        cancelled();
        press(WM_LBUTTONDOWN, 0x01, on);
        interrupt();
        press(WM_LBUTTONUP, 0, on);
        assert!(!cancelled(), "控制 {control}");
    }

    // 同时按着右键，先松左键
    a.set_stage(SessionStage::Streaming);
    a.shared.set_control(true);
    press(WM_LBUTTONDOWN, 0x01, on);
    press(WM_RBUTTONDOWN, 0x03, on);
    interrupt();
    press(WM_LBUTTONUP, 0x02, on);
    press(WM_RBUTTONUP, 0, on);
    assert!(!cancelled());
    assert_eq!(captured(hwnd), null_mut());

    // 按下后移开再松手不算，正常点击照常取消
    press(WM_LBUTTONDOWN, 0x01, on);
    press(WM_LBUTTONUP, 0, off);
    assert!(!cancelled());
    press(WM_LBUTTONDOWN, 0x01, on);
    press(WM_LBUTTONUP, 0, on);
    assert!(cancelled());
}

/// 窗口发给远端的输入，一次取完。
fn sent_input(rx: &mut stream_client::LocalInputReceiver) -> Vec<InputEvent> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let mut all = Vec::new();
    while let Ok(Some(batch)) = rt.block_on(async { tokio::time::timeout(Duration::from_millis(50), rx.recv()).await }) {
        all.extend(batch);
    }
    all
}

fn clicks(events: &[InputEvent]) -> Vec<(MouseButton, bool)> {
    events
        .iter()
        .filter_map(|e| match e {
            InputEvent::MouseButton { button, down } => Some((*button, *down)),
            _ => None,
        })
        .collect()
}

/// 在标题栏按钮上按下、拖到画面里松手：远端没收到过按下，不能收到松开；之后也不能算点了按钮。
#[test]
fn a_press_on_a_caption_button_never_reaches_the_remote() {
    let _serial = WINDOW_TESTS.blocking_lock();
    let a = open("A");
    let hwnd = a.shared.hwnd();
    let (tx, mut rx) = stream_client::input_channel();
    *a.shared.input_tx.lock() = Some(tx);
    a.set_stage(SessionStage::Streaming);
    a.shared.set_control(true);
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut rc) };
    let (_, close) = caption_buttons(rc.right, caption_height(hwnd), window_scale(hwnd))
        .into_iter()
        .find(|(kind, _)| *kind == CaptionButton::Close)
        .unwrap();
    let on_close = ((close.left + close.right) / 2) as isize | (((close.top + close.bottom) / 2) as isize) << 16;
    let video = 300 | (300 << 16);
    let send = |msg, buttons, at: isize| unsafe { SendMessageW(hwnd, msg, buttons, at) };
    let pressed = || *a.shared.caption_pressed.lock();
    sent_input(&mut rx);

    send(WM_LBUTTONDOWN, 0x01, on_close);
    assert_eq!(pressed(), Some(CaptionButton::Close));
    send(WM_LBUTTONUP, 0, video);
    assert_eq!(pressed(), None);
    assert_eq!(clicks(&sent_input(&mut rx)), []);

    // 拖出窗口、切走之后，在外面按下再拖回来松手不能关掉会话
    for gone in [WM_MOUSELEAVE, WM_KILLFOCUS] {
        send(WM_LBUTTONDOWN, 0x01, on_close);
        send(gone, 0, 0);
        assert_eq!(pressed(), None);
        send(WM_LBUTTONUP, 0, on_close);
    }
    assert_eq!(a.poll_event(), None);
    assert_eq!(clicks(&sent_input(&mut rx)), []);

    // 在画面里按着时失焦、或者画面中断，都已经让远端全部松开过，之后松手不能再多发一次松开
    let lose_focus = || {
        send(WM_KILLFOCUS, 0, 0);
        send(WM_LBUTTONUP, 0, video);
    };
    let interrupt = || {
        a.set_stage(SessionStage::Recovering { detail: "" });
        send(WM_LBUTTONUP, 0, video);
        a.set_stage(SessionStage::Streaming);
    };
    for released in [&lose_focus as &dyn Fn(), &interrupt] {
        send(WM_LBUTTONDOWN, 0x01, video);
        released();
        let events = sent_input(&mut rx);
        assert_eq!(clicks(&events), [(MouseButton::Left, true)]);
        assert!(events.contains(&InputEvent::ReleaseAll));
        send(WM_LBUTTONDOWN, 0x01, on_close);
        send(WM_LBUTTONUP, 0, video);
        assert_eq!(clicks(&sent_input(&mut rx)), []);
    }

    // 画面里的点击照常发，按着拖到标题栏上松手也要告诉远端
    for release_at in [video, on_close] {
        send(WM_LBUTTONDOWN, 0x01, video);
        send(WM_LBUTTONUP, 0, release_at);
        assert_eq!(clicks(&sent_input(&mut rx)), [(MouseButton::Left, true), (MouseButton::Left, false)]);
    }
    assert_eq!(a.poll_event(), None);
}

/// 菜单开着时切走，也要通知剪贴板并松开远端的按键；画面恢复期间切回来，剪贴板照样要知道。
#[test]
fn focus_changes_are_reported_with_a_menu_open_and_without_video() {
    let _serial = WINDOW_TESTS.blocking_lock();
    let a = open("A");
    let (hub, queued) = crate::clipboard::detached_hub();
    let (clipboard, _session) = hub.register_session();
    *a.shared.clipboard_ctrl.lock() = Some(clipboard);
    queued();
    let hwnd = a.shared.hwnd();
    let (tx, mut rx) = stream_client::input_channel();
    *a.shared.input_tx.lock() = Some(tx);
    a.set_stage(SessionStage::Streaming);
    a.shared.set_control(true);
    a.shared.with_menu(|| {
        sent_input(&mut rx);
        unsafe { SendMessageW(hwnd, WM_KILLFOCUS, 0, 0) };
        assert!(sent_input(&mut rx).contains(&InputEvent::ReleaseAll));
        assert_eq!(queued(), ["focus lost"]);
    });
    a.set_stage(SessionStage::Recovering { detail: "" });
    unsafe { SendMessageW(hwnd, WM_SETFOCUS, 0, 0) };
    assert_eq!(queued(), ["focus gained"]);
}

/// 最大化时进出全屏，再还原要回到最大化之前的大小。
#[test]
#[ignore = "会显示并最大化一个真实窗口"]
fn leaving_fullscreen_keeps_the_size_from_before_maximizing() {
    let _serial = WINDOW_TESTS.blocking_lock();
    let a = open("A");
    let hwnd = a.shared.hwnd();
    let rect = || unsafe {
        let mut rc: RECT = std::mem::zeroed();
        GetWindowRect(hwnd, &mut rc);
        (rc.left, rc.top, rc.right, rc.bottom)
    };
    let toggle = || unsafe { SendMessageW(hwnd, WM_APP_HOTKEY, HOTKEY_FULLSCREEN, 0) };
    unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    let normal = rect();
    toggle();
    let full = rect();
    assert_ne!(full, normal);
    toggle();
    assert_eq!(rect(), normal);

    unsafe { ShowWindow(hwnd, SW_MAXIMIZE) };
    let maximized = rect();
    for _ in 0..2 {
        toggle();
        assert_eq!(rect(), full);
        assert_eq!(unsafe { IsZoomed(hwnd) }, 0);
        toggle();
        assert_eq!(rect(), maximized);
        assert_ne!(unsafe { IsZoomed(hwnd) }, 0);
    }
    unsafe { ShowWindow(hwnd, SW_RESTORE) };
    assert_eq!(rect(), normal);
}

#[test]
fn opening_a_menu_releases_every_held_key() {
    let _serial = WINDOW_TESTS.blocking_lock();
    let a = open("A");
    let (tx, mut rx) = stream_client::input_channel();
    *a.shared.input_tx.lock() = Some(tx);
    for hid in [HID_LCTRL, HID_LALT, 0x1A] {
        a.shared.keyboard.lock().handle_key(hid, true, true, ShortcutPrefix::default(), false);
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    a.shared.with_menu(|| {
        assert!(a.shared.menu_open.load(Ordering::Relaxed));
        let sent = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), rx.recv()).await });
        assert_eq!(sent, Ok(Some(vec![InputEvent::ReleaseAll])));
    });
    assert!(!a.shared.menu_open.load(Ordering::Relaxed));
    // 菜单开着时松开的键收不到，本地不能还当它们按着，否则单按 F 会变成快捷键
    let next = a.shared.keyboard.lock().handle_key(HID_F, true, true, ShortcutPrefix::default(), false);
    assert_eq!(next.action, KeyAction::ForwardRemote);
}

#[test]
fn monitor_hotkeys_respect_single_dual_missing_and_window_isolation() {
    let _serial = WINDOW_TESTS.blocking_lock();
    let make_hud = |monitors: Vec<stream_proto::MonitorInfo>, active_monitor: i32| HudSnapshot {
        capture_ms: None,
        encode_ms: None,
        rtt_ms: None,
        decode_ms: None,
        capture_to_decode_ms: None,
        decode_to_present_ms: None,
        show_present_row: false,
        rx_mbps: 0.0,
        fps: 60.0,
        net_loss_pct: None,
        final_loss_pct: None,
        rtt_history: Vec::new(),
        profile_label: "1080p60".into(),
        active_profile: VideoProfile::default(),
        monitors,
        active_monitor,
        route_kind: stream_client::RouteKind::Lan,
        audio_enabled: false,
        available_codecs: vec![Codec::H264],
        elapsed_secs: 1,
        follow_host_resolution: false,
        auto_resolution: true,
        encoder_kbps: None,
        network_sim: Default::default(),
        host_encoders: Vec::new(),
        chosen_encoder: None,
        host_encoder: None,
        bandwidth_limited: false,
        latency_mode: stream_proto::LatencyMode::LowLatency,
        playout_ms: None,
        audio_offset_ms: 0,
    };

    let mon = |index: u32, is_primary: bool| stream_proto::MonitorInfo {
        index,
        name: format!("屏 {}", index + 1),
        width: if is_primary { 2560 } else { 1920 },
        height: if is_primary { 1440 } else { 1080 },
        is_primary,
    };

    let a = open("A");
    let b = open("B");
    let (ha, hb) = (a.shared.hwnd(), b.shared.hwnd());

    // 独立设置快捷键前缀
    a.set_shortcut_prefix(ShortcutPrefix::CtrlAltShift);
    assert_eq!(a.shared.shortcut_prefix.load(Ordering::Relaxed), ShortcutPrefix::CtrlAltShift.to_u8());
    assert_eq!(b.shared.shortcut_prefix.load(Ordering::Relaxed), ShortcutPrefix::CtrlLeftAlt.to_u8());

    // A 为单屏，B 为双屏
    *a.shared.hud.lock() = Some(make_hud(vec![mon(0, true)], 0));
    *b.shared.hud.lock() = Some(make_hud(vec![mon(0, true), mon(1, false)], -1));
    a.shared.actions.lock().clear();
    b.shared.actions.lock().clear();

    // 单屏循环无动作、无提示
    unsafe { SendMessageW(ha, WM_APP_HOTKEY, HOTKEY_CYCLE_MONITOR, 0) };
    assert!(a.shared.actions.lock().is_empty());
    assert!(a.shared.toast.lock().is_none());

    // A 请求不存在的屏 3：弹出 toast 并触发 peek，不发 SetMonitor
    unsafe { SendMessageW(ha, WM_APP_HOTKEY, HOTKEY_MONITOR_3, 0) };
    assert!(a.shared.actions.lock().is_empty());
    assert!(a.shared.toast.lock().as_ref().is_some_and(|(t, _)| t.contains("没有屏 3")));
    assert!(a.shared.peek_until.lock().is_some());
    assert!(b.shared.toast.lock().is_none());

    // B 循环切屏从主屏 0 切到屏 1，再切回屏 0，不影响 A
    unsafe { SendMessageW(hb, WM_APP_HOTKEY, HOTKEY_CYCLE_MONITOR, 0) };
    assert_eq!(b.shared.actions.lock().pop_front(), Some(UiAction::SetMonitor(1)));
    assert_eq!(b.shared.hud.lock().as_ref().unwrap().active_monitor, 1);
    assert!(a.shared.actions.lock().is_empty());

    unsafe { SendMessageW(hb, WM_APP_HOTKEY, HOTKEY_MONITOR_1, 0) };
    assert_eq!(b.shared.actions.lock().pop_front(), Some(UiAction::SetMonitor(0)));

    // 热插拔新增第 3 块屏后，直达屏 3 生效
    *b.shared.hud.lock() = Some(make_hud(vec![mon(0, true), mon(1, false), mon(2, false)], 0));
    unsafe { SendMessageW(hb, WM_APP_HOTKEY, HOTKEY_MONITOR_3, 0) };
    assert_eq!(b.shared.actions.lock().pop_front(), Some(UiAction::SetMonitor(2)));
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
        let summary = run_client_session(&ep, conn.clone(), Box::new(sink), opts).await.unwrap();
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
    let _serial = WINDOW_TESTS.lock().await;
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

/// 能锁鼠标的会话窗口：640×480 的画面，被控端支持相对位移，正在控制。
fn open_game(name: &str) -> (WinSessionHandle, stream_client::LocalInputReceiver) {
    let a = open(name);
    let (tx, rx) = stream_client::input_channel();
    *a.shared.input_tx.lock() = Some(tx);
    a.shared.video_w.store(640, Ordering::Relaxed);
    a.shared.video_h.store(480, Ordering::Relaxed);
    a.shared.host_relative_mouse.store(true, Ordering::Relaxed);
    a.set_stage(SessionStage::Streaming);
    a.shared.set_control(true);
    (a, rx)
}

/// 把假光标放到画面里的某一处，`y` 从画面顶边算起。
fn put_cursor(a: &WinSessionHandle, y: i32) {
    let picture = a.shared.video_screen_rect().unwrap();
    MOUSE.lock().cursor = ((picture.left + picture.right) / 2, picture.top + y);
}

fn locked(a: &WinSessionHandle) -> bool {
    a.shared.relative_mouse_locked.load(Ordering::Relaxed)
}

fn override_mode(a: &WinSessionHandle) -> RelativeMouseOverride {
    RelativeMouseOverride::from_u8(a.shared.relative_mouse_override.load(Ordering::Relaxed))
}

#[test]
fn mouse_lock_hotkey_only_claims_what_really_happened() {
    let _serial = WINDOW_TESTS.blocking_lock();
    let (a, _rx) = open_game("A");
    let press = || {
        unsafe { SendMessageW(a.shared.hwnd(), WM_APP_HOTKEY, HOTKEY_RELATIVE_MOUSE, 0) };
        a.shared.toast.lock().clone().unwrap().0
    };

    a.shared.set_control(false);
    assert!(press().contains("仅观看"));
    assert!(!locked(&a));
    assert_eq!(override_mode(&a), RelativeMouseOverride::Auto);

    a.shared.set_control(true);
    a.shared.host_relative_mouse.store(false, Ordering::Relaxed);
    assert!(press().contains("不支持"));
    assert!(!locked(&a));
    a.shared.host_relative_mouse.store(true, Ordering::Relaxed);

    // 光标在画面顶上：锁住的位置要让开工具条
    put_cursor(&a, 2);
    assert!(press().contains("已锁定"));
    assert!(locked(&a));
    assert_eq!(override_mode(&a), RelativeMouseOverride::ForceOn);
    assert!(MOUSE.lock().cursor.1 >= a.shared.toolbar_screen_bottom());
    assert!(press().contains("已解锁"));
    assert!(!locked(&a));
    assert_eq!(MOUSE.lock().raw_target, 0);

    // 远端光标隐藏、本机光标停在标题栏上：按快捷键照样能锁，仍是自动
    a.shared.cursor_visible.store(false, Ordering::Relaxed);
    put_cursor(&a, -10);
    assert!(press().contains("已锁定"));
    assert!(locked(&a));
    assert_eq!(override_mode(&a), RelativeMouseOverride::Auto);
    press();

    // 系统不让限制光标：不能留下半锁定
    MOUSE.lock().refuse_clip = true;
    let msg = press();
    let raw_target = MOUSE.lock().raw_target;
    MOUSE.lock().refuse_clip = false;
    assert!(msg.contains("没能锁定"), "{msg}");
    assert!(!locked(&a));
    assert_eq!(raw_target, 0);
    assert_eq!(override_mode(&a), RelativeMouseOverride::Auto);
}

/// 切走后要在画面里点一下才重新锁定；菜单开着时临时放开。锁着时点击不带绝对位置。
#[test]
fn mouse_lock_follows_focus_clicks_and_menus() {
    let _serial = WINDOW_TESTS.blocking_lock();
    let (a, mut rx) = open_game("A");
    let hwnd = a.shared.hwnd();
    let video = 300 | (300 << 16);
    let send = |msg, buttons| unsafe { SendMessageW(hwnd, msg, buttons, video) };
    a.shared.cursor_visible.store(false, Ordering::Relaxed);
    put_cursor(&a, 200);
    send(WM_MOUSEMOVE, 0);
    assert!(locked(&a));

    for leave in [WM_KILLFOCUS, WM_ACTIVATE] {
        send(leave, WA_INACTIVE as usize);
        assert!(!locked(&a));
        assert!(!MOUSE.lock().clipped);
        send(WM_MOUSEMOVE, 0);
        assert!(!locked(&a), "切回来还没点击就锁住了");
        sent_input(&mut rx);
        send(WM_LBUTTONDOWN, 0x01);
        assert!(locked(&a));
        send(WM_LBUTTONUP, 0);
        let events = sent_input(&mut rx);
        assert_eq!(clicks(&events), [(MouseButton::Left, true), (MouseButton::Left, false)]);
        assert!(!events.iter().any(|e| matches!(e, InputEvent::MouseMove { .. })), "{events:?}");
    }

    a.shared.with_menu(|| assert!(!locked(&a)));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !locked(&a) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(locked(&a), "菜单关掉后没有重新锁定");
}

/// 从锁着鼠标的窗口切到另一个窗口：新窗口先锁上，旧窗口才收到失焦，不能把新窗口的一起放掉。
#[test]
fn losing_focus_never_releases_a_mouse_locked_by_another_window() {
    let _serial = WINDOW_TESTS.blocking_lock();
    let (a, _rx_a) = open_game("A");
    let (b, _rx_b) = open_game("B");
    let send = |w: &WinSessionHandle, msg, wparam| unsafe { SendMessageW(w.shared.hwnd(), msg, wparam, 0) };
    for w in [&a, &b] {
        put_cursor(w, 200);
        send(w, WM_APP_HOTKEY, HOTKEY_RELATIVE_MOUSE);
        assert!(locked(w));
    }
    send(&a, WM_KILLFOCUS, 0);
    assert!(!locked(&a));
    assert!(locked(&b));
    assert_eq!(MOUSE.lock().raw_target, b.shared.hwnd() as usize);
    assert!(MOUSE.lock().clipped);

    send(&b, WM_KILLFOCUS, 0);
    assert_eq!(MOUSE.lock().raw_target, 0);
    assert!(!MOUSE.lock().clipped);
}
