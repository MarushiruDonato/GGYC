//! Windows 控制端：原生视频窗口、D3D11/D3D12 硬解上屏、键鼠采集、远端光标、声音播放，
//! 以及覆盖在视频上的顶部滑出工具条、右下角状态角标、连接进度与失败诊断页。
//!
//! - 窗口与叠加层由 [`WinSessionHandle`] 持有，可在发起连接前立刻打开并在重连/重试时复用。
//! - 媒体管线由 [`WinVideoSink`] 持有，连上后绑定到同一窗口并在断开时拆除。
//! - 快捷键（Ctrl+Alt+Shift 加一个键）：Z 开关控制，F 切换全屏，Q 退出。

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app as gst_app;
use gstreamer_video::prelude::*;
use stream_client::{DecodeSample, HudSnapshot, UiAction, VideoSink};
use stream_proto::{
    Codec, CompletedFrame, CursorShape, InputEvent, MouseButton, input::hid_to_win_scancode,
};
use tokio::sync::mpsc;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, BeginPaint, ClientToScreen,
        CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject, EndPaint, GetMonitorInfoW,
        GetStockObject, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        PAINTSTRUCT,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, ReleaseCapture, SetCapture},
        WindowsAndMessaging::*,
    },
};

use crate::overlay::{
    ConnectStep, HitRect, MainButtonKind, STATS_COMPACT_H, STATS_COMPACT_W, SessionStage,
    SessionWindowEvent, TOOLBAR_HEIGHT, ToolbarDrawInfo, ToolbarItemKind, copy_text_to_clipboard,
    paint_stage_screen, paint_stats_badge, paint_toolbar, pt_in_rect, show_quality_menu,
    show_special_keys_menu, sync_overlay_positions, update_toolbar_auto_visibility, wide,
};

const WM_APP_QUIT: u32 = WM_APP + 1;
const WM_APP_CURSOR: u32 = WM_APP + 2;
const WM_APP_TITLE: u32 = WM_APP + 3;
const WM_APP_REFRESH_OVERLAYS: u32 = WM_APP + 4;

const CHILD_TIMER: usize = 1;
const OVERLAY_TIMER: usize = 2;

const HID_Z: u16 = 0x1D;
const HID_F: u16 = 0x09;
const HID_Q: u16 = 0x14;

/// 窗口线程和会话线程共用的状态。
struct Shared {
    hwnd: AtomicUsize,
    toolbar_hwnd: AtomicUsize,
    stats_hwnd: AtomicUsize,
    device_name: String,
    input_tx: Mutex<Option<mpsc::UnboundedSender<InputEvent>>>,
    actions: Mutex<VecDeque<UiAction>>,
    window_events: Mutex<VecDeque<SessionWindowEvent>>,
    stage: Mutex<SessionStage>,
    hud: Mutex<Option<HudSnapshot>>,
    control: AtomicBool,
    audio_enabled: AtomicBool,
    toolbar_pinned: AtomicBool,
    toolbar_visible: AtomicBool,
    stats_expanded: AtomicBool,
    menu_open: AtomicBool,
    video_w: AtomicU32,
    video_h: AtomicU32,
    cursor_src: Mutex<Option<(CursorShape, u32)>>,
    hcursor: AtomicUsize,
    system_cursor: AtomicUsize,
    cursor_visible: AtomicBool,
    title: Mutex<String>,
    pressed: Mutex<HashSet<u16>>,
    windowed: Mutex<Option<(isize, RECT)>>,
    scan_to_hid: HashMap<(u16, bool), u16>,
    main_hits: Mutex<Vec<HitRect<MainButtonKind>>>,
    main_hover: Mutex<Option<MainButtonKind>>,
    toolbar_hits: Mutex<Vec<HitRect<ToolbarItemKind>>>,
    toolbar_hover: Mutex<Option<ToolbarItemKind>>,
    toast: Mutex<Option<(String, Instant)>>,
    copied_until: Mutex<Option<Instant>>,
    peek_until: Mutex<Option<Instant>>,
    leave_since: Mutex<Option<Instant>>,
}

/// 窗口过程和键盘钩子是全局回调，只能从这里拿到状态。同一时间只有一个活跃会话窗口。
static CURRENT: Mutex<Option<Arc<Shared>>> = Mutex::new(None);

fn current() -> Option<Arc<Shared>> {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

impl Shared {
    fn hwnd(&self) -> HWND {
        self.hwnd.load(Ordering::Relaxed) as HWND
    }

    fn toolbar_hwnd(&self) -> HWND {
        self.toolbar_hwnd.load(Ordering::Relaxed) as HWND
    }

    fn stats_hwnd(&self) -> HWND {
        self.stats_hwnd.load(Ordering::Relaxed) as HWND
    }

    fn is_streaming(&self) -> bool {
        matches!(*self.stage.lock().unwrap(), SessionStage::Streaming)
    }

    fn send(&self, ev: InputEvent) {
        if let Some(tx) = self.input_tx.lock().unwrap().as_ref() {
            let _ = tx.send(ev);
        }
    }

    fn push_action(&self, action: UiAction) {
        self.actions.lock().unwrap().push_back(action);
    }

    fn push_window_event(&self, ev: SessionWindowEvent) {
        self.window_events.lock().unwrap().push_back(ev);
    }

    fn release_all(&self) {
        let mut pressed = self.pressed.lock().unwrap();
        if !pressed.is_empty() {
            pressed.clear();
        }
        self.send(InputEvent::ReleaseAll);
    }

    fn video_rect(&self) -> Option<(f64, f64, f64, f64)> {
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        if unsafe { GetClientRect(self.hwnd(), &mut rc) } == 0 {
            return None;
        }
        let (cw, ch) = (f64::from(rc.right - rc.left), f64::from(rc.bottom - rc.top));
        let (vw, vh) = (
            f64::from(self.video_w.load(Ordering::Relaxed)),
            f64::from(self.video_h.load(Ordering::Relaxed)),
        );
        if cw < 1.0 || ch < 1.0 || vw < 1.0 || vh < 1.0 {
            return None;
        }
        let scale = (cw / vw).min(ch / vh);
        let (dw, dh) = (vw * scale, vh * scale);
        Some(((cw - dw) / 2.0, (ch - dh) / 2.0, dw, dh))
    }

    fn send_mouse_move(&self, lparam: LPARAM) {
        let Some((ox, oy, dw, dh)) = self.video_rect() else {
            return;
        };
        let px = f64::from((lparam & 0xFFFF) as u16 as i16);
        let py = f64::from(((lparam >> 16) & 0xFFFF) as u16 as i16);
        let fx = ((px - ox) / dw).clamp(0.0, 1.0);
        let fy = ((py - oy) / dh).clamp(0.0, 1.0);
        self.send(InputEvent::MouseMove {
            x: (fx * 65535.0).round() as u16,
            y: (fy * 65535.0).round() as u16,
        });
    }

    fn set_control(&self, on: bool) {
        diag::log!("win-client: 控制 {}", if on { "开" } else { "关" });
        self.control.store(on, Ordering::Relaxed);
        if !on {
            self.release_all();
        }
        self.push_action(UiAction::SetControl(on));
        refresh_cursor(self);
        self.request_overlay_refresh();
    }

    fn set_audio(&self, on: bool) {
        self.audio_enabled.store(on, Ordering::Relaxed);
        self.push_action(UiAction::SetAudio(on));
        self.request_overlay_refresh();
    }

    fn is_fullscreen(&self) -> bool {
        self.windowed.lock().unwrap().is_some()
    }

    fn toggle_fullscreen(&self) {
        let hwnd = self.hwnd();
        let mut saved = self.windowed.lock().unwrap();
        unsafe {
            match saved.take() {
                Some((style, rc)) => {
                    SetWindowLongPtrW(hwnd, GWL_STYLE, style);
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        rc.left,
                        rc.top,
                        rc.right - rc.left,
                        rc.bottom - rc.top,
                        SWP_NOZORDER | SWP_FRAMECHANGED,
                    );
                }
                None => {
                    let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                    let mut rc: RECT = std::mem::zeroed();
                    GetWindowRect(hwnd, &mut rc);
                    let mut mi: MONITORINFO = std::mem::zeroed();
                    mi.cbSize = size_of::<MONITORINFO>() as u32;
                    if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi) == 0 {
                        return;
                    }
                    *saved = Some((style, rc));
                    SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE) as isize);
                    let m = mi.rcMonitor;
                    SetWindowPos(
                        hwnd,
                        null_mut(),
                        m.left,
                        m.top,
                        m.right - m.left,
                        m.bottom - m.top,
                        SWP_NOZORDER | SWP_FRAMECHANGED,
                    );
                }
            }
        }
        drop(saved);
        self.request_overlay_refresh();
    }

    fn request_overlay_refresh(&self) {
        let hwnd = self.hwnd();
        if !hwnd.is_null() {
            unsafe { PostMessageW(hwnd, WM_APP_REFRESH_OVERLAYS, 0, 0) };
        }
    }

    fn sync_overlays(&self) {
        let streaming = self.is_streaming();
        let vis = self.toolbar_visible.load(Ordering::Relaxed);
        let exp = self.stats_expanded.load(Ordering::Relaxed);
        sync_overlay_positions(
            self.hwnd(),
            self.toolbar_hwnd(),
            self.stats_hwnd(),
            streaming,
            vis,
            exp,
        );
        unsafe {
            if !self.hwnd().is_null() && !streaming {
                InvalidateRect(self.hwnd(), null(), 0);
            }
            if !self.toolbar_hwnd().is_null() && streaming && vis {
                InvalidateRect(self.toolbar_hwnd(), null(), 0);
            }
            if !self.stats_hwnd().is_null() && streaming {
                InvalidateRect(self.stats_hwnd(), null(), 0);
            }
        }
    }

    fn rebuild_cursor(&self) {
        let new_cursor = {
            let src = self.cursor_src.lock().unwrap();
            let system = src.as_ref().and_then(|(shape, _)| shape.system);
            let system = if std::env::var_os("GGYC_BITMAP_CURSOR").is_some() { None } else { system };
            self.system_cursor.store(
                system.map_or(0, |which| crate::cursor::system_cursor_handle(which) as usize),
                Ordering::Relaxed,
            );
            match (&*src, self.video_rect()) {
                _ if system.is_some() => 0,
                (Some((shape, source_w)), Some((_, _, dw, _))) if *source_w > 0 => {
                    let scale = dw / f64::from(*source_w) * f64::from(shape.scale_percent.max(1)) / 100.0;
                    make_cursor(shape, scale)
                }
                _ => 0,
            }
        };
        let old = self.hcursor.swap(new_cursor, Ordering::Relaxed);
        refresh_cursor(self);
        if old != 0 {
            unsafe { DestroyIcon(old as HICON) };
        }
    }
}

fn refresh_cursor(shared: &Shared) {
    unsafe {
        let mut pt: POINT = std::mem::zeroed();
        if GetCursorPos(&mut pt) != 0 && WindowFromPoint(pt) == shared.hwnd() {
            PostMessageW(shared.hwnd(), WM_SETCURSOR, shared.hwnd() as WPARAM, HTCLIENT as LPARAM);
        }
    }
}

fn make_cursor(shape: &CursorShape, scale: f64) -> usize {
    if !shape.is_valid() {
        return 0;
    }
    let (sw, sh) = (usize::from(shape.width), usize::from(shape.height));
    let dw = ((sw as f64 * scale).round() as usize).clamp(1, 256);
    let dh = ((sh as f64 * scale).round() as usize).clamp(1, 256);
    let mut bgra = vec![0u8; dw * dh * 4];
    let sample = |x: usize, y: usize| -> [f64; 4] {
        let i = (y.min(sh - 1) * sw + x.min(sw - 1)) * 4;
        let a = f64::from(shape.rgba[i + 3]) / 255.0;
        [
            f64::from(shape.rgba[i]) * a,
            f64::from(shape.rgba[i + 1]) * a,
            f64::from(shape.rgba[i + 2]) * a,
            a,
        ]
    };
    for y in 0..dh {
        let fy = ((y as f64 + 0.5) * sh as f64 / dh as f64 - 0.5).max(0.0);
        let (y0, ty) = (fy.floor() as usize, fy.fract());
        for x in 0..dw {
            let fx = ((x as f64 + 0.5) * sw as f64 / dw as f64 - 0.5).max(0.0);
            let (x0, tx) = (fx.floor() as usize, fx.fract());
            let (p00, p10, p01, p11) =
                (sample(x0, y0), sample(x0 + 1, y0), sample(x0, y0 + 1), sample(x0 + 1, y0 + 1));
            let mut px = [0f64; 4];
            for c in 0..4 {
                let top = p00[c] * (1.0 - tx) + p10[c] * tx;
                let bottom = p01[c] * (1.0 - tx) + p11[c] * tx;
                px[c] = top * (1.0 - ty) + bottom * ty;
            }
            let a = px[3];
            let un = |v: f64| if a > 0.0 { (v / a).round().clamp(0.0, 255.0) as u8 } else { 0 };
            let o = (y * dw + x) * 4;
            bgra[o] = un(px[2]);
            bgra[o + 1] = un(px[1]);
            bgra[o + 2] = un(px[0]);
            bgra[o + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    unsafe {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: dw as i32,
            biHeight: -(dh as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits: *mut core::ffi::c_void = null_mut();
        let color = CreateDIBSection(null_mut(), &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if color.is_null() || bits.is_null() {
            return 0;
        }
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), bgra.len());
        let mask = CreateBitmap(dw as i32, dh as i32, 1, 1, null());
        let info = ICONINFO {
            fIcon: 0,
            xHotspot: ((f64::from(shape.hot_x) * scale).round() as u32).min(dw as u32 - 1),
            yHotspot: ((f64::from(shape.hot_y) * scale).round() as u32).min(dh as u32 - 1),
            hbmMask: mask,
            hbmColor: color,
        };
        let cursor = CreateIconIndirect(&info);
        DeleteObject(color);
        DeleteObject(mask);
        cursor as usize
    }
}

unsafe extern "system" fn toolbar_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(shared) = current() else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe { GetClientRect(hwnd, &mut rc) };

            let hud_clone = shared.hud.lock().unwrap().clone();
            let hover = *shared.toolbar_hover.lock().unwrap();
            let toast_text = {
                let mut t = shared.toast.lock().unwrap();
                match t.as_ref() {
                    Some((text, until)) if Instant::now() < *until => Some(text.clone()),
                    Some(_) => {
                        *t = None;
                        None
                    }
                    None => None,
                }
            };
            let info = ToolbarDrawInfo {
                device_name: &shared.device_name,
                hud: hud_clone.as_ref(),
                control: shared.control.load(Ordering::Relaxed),
                audio_enabled: shared.audio_enabled.load(Ordering::Relaxed),
                fullscreen: shared.is_fullscreen(),
                pinned: shared.toolbar_pinned.load(Ordering::Relaxed),
                hover,
                toast: toast_text.as_deref(),
            };
            let hits = paint_toolbar(hdc, rc, &info);
            *shared.toolbar_hits.lock().unwrap() = hits;
            unsafe { EndPaint(hwnd, &mut ps) };
            return 0;
        }
        WM_MOUSEMOVE => {
            let x = (lparam & 0xFFFF) as u16 as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
            let hit = shared
                .toolbar_hits
                .lock()
                .unwrap()
                .iter()
                .find(|h| pt_in_rect(&h.rect, x, y))
                .map(|h| h.kind);
            let mut hov = shared.toolbar_hover.lock().unwrap();
            if *hov != hit {
                *hov = hit;
                drop(hov);
                unsafe { InvalidateRect(hwnd, null(), 0) };
            }
            return 0;
        }
        WM_LBUTTONUP => {
            let x = (lparam & 0xFFFF) as u16 as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
            let hit = shared
                .toolbar_hits
                .lock()
                .unwrap()
                .iter()
                .find(|h| pt_in_rect(&h.rect, x, y))
                .cloned();
            if let Some(hit) = hit {
                match hit.kind {
                    ToolbarItemKind::Monitor(idx) => {
                        shared.push_action(UiAction::SetMonitor(idx));
                    }
                    ToolbarItemKind::Control => {
                        let next = !shared.control.load(Ordering::Relaxed);
                        shared.set_control(next);
                    }
                    ToolbarItemKind::Audio => {
                        let next = !shared.audio_enabled.load(Ordering::Relaxed);
                        shared.set_audio(next);
                    }
                    ToolbarItemKind::Quality => {
                        let mut pt = POINT { x: hit.rect.left, y: hit.rect.bottom };
                        unsafe { ClientToScreen(hwnd, &mut pt) };
                        shared.menu_open.store(true, Ordering::Relaxed);
                        let hud = shared.hud.lock().unwrap().clone();
                        let action = show_quality_menu(shared.hwnd(), pt, hud.as_ref());
                        shared.menu_open.store(false, Ordering::Relaxed);
                        if let Some(act) = action {
                            shared.push_action(act);
                        }
                    }
                    ToolbarItemKind::SpecialKeys => {
                        let mut pt = POINT { x: hit.rect.left, y: hit.rect.bottom };
                        unsafe { ClientToScreen(hwnd, &mut pt) };
                        shared.menu_open.store(true, Ordering::Relaxed);
                        let events = show_special_keys_menu(shared.hwnd(), pt);
                        shared.menu_open.store(false, Ordering::Relaxed);
                        for ev in events {
                            shared.send(ev);
                        }
                    }
                    ToolbarItemKind::FileTransfer => {
                        *shared.toast.lock().unwrap() = Some((
                            "文件传输功能计划在 M4 阶段上线".to_string(),
                            Instant::now() + Duration::from_secs(3),
                        ));
                        unsafe { InvalidateRect(hwnd, null(), 0) };
                    }
                    ToolbarItemKind::Fullscreen => {
                        shared.toggle_fullscreen();
                    }
                    ToolbarItemKind::Pin => {
                        let next = !shared.toolbar_pinned.load(Ordering::Relaxed);
                        shared.toolbar_pinned.store(next, Ordering::Relaxed);
                        unsafe { InvalidateRect(hwnd, null(), 0) };
                    }
                    ToolbarItemKind::Disconnect => {
                        shared.push_action(UiAction::Quit);
                        shared.push_window_event(SessionWindowEvent::CancelOrClose);
                    }
                }
            }
            return 0;
        }
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as LRESULT,
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn stats_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(shared) = current() else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe { GetClientRect(hwnd, &mut rc) };
            let hud = shared.hud.lock().unwrap().clone();
            let expanded = shared.stats_expanded.load(Ordering::Relaxed);
            paint_stats_badge(hdc, rc, hud.as_ref(), expanded);
            unsafe { EndPaint(hwnd, &mut ps) };
            return 0;
        }
        WM_LBUTTONUP => {
            let next = !shared.stats_expanded.load(Ordering::Relaxed);
            shared.stats_expanded.store(next, Ordering::Relaxed);
            shared.sync_overlays();
            return 0;
        }
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as LRESULT,
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(shared) = current() else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    let streaming = shared.is_streaming();
    let control = streaming && shared.control.load(Ordering::Relaxed);
    let button = |button: MouseButton, down: bool| {
        if control {
            unsafe {
                if down {
                    SetCapture(hwnd);
                } else {
                    ReleaseCapture();
                }
            }
            shared.send_mouse_move(lparam);
            shared.send(InputEvent::MouseButton { button, down });
        }
    };
    match msg {
        WM_CLOSE => {
            shared.push_action(UiAction::Quit);
            shared.push_window_event(SessionWindowEvent::CancelOrClose);
            return 0;
        }
        WM_APP_QUIT => {
            let tb = shared.toolbar_hwnd.swap(0, Ordering::Relaxed) as HWND;
            let st = shared.stats_hwnd.swap(0, Ordering::Relaxed) as HWND;
            unsafe {
                if !tb.is_null() {
                    DestroyWindow(tb);
                }
                if !st.is_null() {
                    DestroyWindow(st);
                }
                DestroyWindow(hwnd);
            }
            return 0;
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        WM_PAINT if !streaming => {
            let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe { GetClientRect(hwnd, &mut rc) };
            let stage = shared.stage.lock().unwrap().clone();
            let hover = *shared.main_hover.lock().unwrap();
            let copied = shared
                .copied_until
                .lock()
                .unwrap()
                .is_some_and(|u| Instant::now() < u);
            let hits = paint_stage_screen(hdc, rc, &shared.device_name, &stage, hover, copied);
            *shared.main_hits.lock().unwrap() = hits;
            unsafe { EndPaint(hwnd, &mut ps) };
            return 0;
        }
        WM_TIMER if wparam == CHILD_TIMER => {
            unsafe {
                let mut child = GetWindow(hwnd, GW_CHILD);
                while !child.is_null() {
                    if IsWindowEnabled(child) != 0 {
                        EnableWindow(child, 0);
                    }
                    child = GetWindow(child, GW_HWNDNEXT);
                }
            }
            return 0;
        }
        WM_TIMER if wparam == OVERLAY_TIMER => {
            if streaming {
                let pinned = shared.toolbar_pinned.load(Ordering::Relaxed);
                let menu_open = shared.menu_open.load(Ordering::Relaxed);
                let cur_vis = shared.toolbar_visible.load(Ordering::Relaxed);
                let mut peek = shared.peek_until.lock().unwrap();
                let mut leave = shared.leave_since.lock().unwrap();
                let next_vis = update_toolbar_auto_visibility(
                    hwnd, pinned, menu_open, &mut peek, &mut leave, cur_vis,
                );
                drop(peek);
                drop(leave);
                if next_vis != cur_vis {
                    shared.toolbar_visible.store(next_vis, Ordering::Relaxed);
                    shared.sync_overlays();
                }
            } else {
                // 检查“已复制”提示是否过期
                let expired = {
                    let mut c = shared.copied_until.lock().unwrap();
                    if c.is_some_and(|u| Instant::now() >= u) {
                        *c = None;
                        true
                    } else {
                        false
                    }
                };
                if expired {
                    unsafe { InvalidateRect(hwnd, null(), 0) };
                }
            }
            return 0;
        }
        WM_SIZE | WM_MOVE | WM_WINDOWPOSCHANGED => {
            shared.sync_overlays();
            if msg == WM_SIZE {
                unsafe { PostMessageW(hwnd, WM_APP_CURSOR, 0, 0) };
            }
        }
        WM_APP_REFRESH_OVERLAYS => {
            shared.sync_overlays();
            return 0;
        }
        WM_APP_CURSOR => {
            shared.rebuild_cursor();
            return 0;
        }
        WM_APP_TITLE => {
            let title = wide(&shared.title.lock().unwrap());
            unsafe { SetWindowTextW(hwnd, title.as_ptr()) };
            return 0;
        }
        WM_SETCURSOR if (lparam & 0xFFFF) as u32 == HTCLIENT => {
            let remote = match shared.system_cursor.load(Ordering::Relaxed) {
                0 => shared.hcursor.load(Ordering::Relaxed),
                system => system,
            };
            unsafe {
                if control && remote != 0 {
                    let visible = shared.cursor_visible.load(Ordering::Relaxed);
                    SetCursor(if visible { remote as HCURSOR } else { null_mut() });
                } else {
                    SetCursor(LoadCursorW(null_mut(), IDC_ARROW));
                }
            }
            return 1;
        }
        WM_KILLFOCUS => {
            if control {
                shared.release_all();
            }
        }
        WM_MOUSEMOVE => {
            if !streaming {
                let x = (lparam & 0xFFFF) as u16 as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
                let hit = shared
                    .main_hits
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|h| pt_in_rect(&h.rect, x, y))
                    .map(|h| h.kind);
                let mut hov = shared.main_hover.lock().unwrap();
                if *hov != hit {
                    *hov = hit;
                    drop(hov);
                    unsafe { InvalidateRect(hwnd, null(), 0) };
                }
                return 0;
            }
            if control {
                shared.send_mouse_move(lparam);
            }
            return 0;
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            if streaming {
                button(MouseButton::Left, true);
            }
            return 0;
        }
        WM_LBUTTONUP => {
            if !streaming {
                let x = (lparam & 0xFFFF) as u16 as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
                let hit = shared
                    .main_hits
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|h| pt_in_rect(&h.rect, x, y))
                    .map(|h| h.kind);
                if let Some(kind) = hit {
                    match kind {
                        MainButtonKind::Cancel => {
                            shared.push_window_event(SessionWindowEvent::CancelOrClose);
                        }
                        MainButtonKind::Retry => {
                            shared.push_window_event(SessionWindowEvent::Retry);
                        }
                        MainButtonKind::OpenDiagnostics => {
                            shared.push_window_event(SessionWindowEvent::OpenDiagnostics);
                        }
                        MainButtonKind::CopyDiagnostics => {
                            let text = match &*shared.stage.lock().unwrap() {
                                SessionStage::Failed { reason, diagnostics } => {
                                    format!("{reason}\n\n{diagnostics}")
                                }
                                _ => String::new(),
                            };
                            if !text.is_empty() && copy_text_to_clipboard(hwnd, &text) {
                                *shared.copied_until.lock().unwrap() =
                                    Some(Instant::now() + Duration::from_secs(2));
                                unsafe { InvalidateRect(hwnd, null(), 0) };
                            }
                        }
                    }
                }
                return 0;
            }
            button(MouseButton::Left, false);
            return 0;
        }
        WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => {
            button(MouseButton::Right, true);
            return 0;
        }
        WM_RBUTTONUP => {
            button(MouseButton::Right, false);
            return 0;
        }
        WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => {
            button(MouseButton::Middle, true);
            return 0;
        }
        WM_MBUTTONUP => {
            button(MouseButton::Middle, false);
            return 0;
        }
        WM_XBUTTONDOWN | WM_XBUTTONDBLCLK | WM_XBUTTONUP => {
            let which = if (wparam >> 16) & 0xFFFF == 1 {
                MouseButton::Back
            } else {
                MouseButton::Forward
            };
            button(which, msg != WM_XBUTTONUP);
            return 1;
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            if control {
                let delta = ((wparam >> 16) & 0xFFFF) as u16 as i16;
                shared.send(if msg == WM_MOUSEWHEEL {
                    InputEvent::Wheel { dx: 0, dy: delta }
                } else {
                    InputEvent::Wheel { dx: delta, dy: 0 }
                });
            }
            return 0;
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// 低级键盘钩子：窗口在前台且处于串流状态时拦截按键并转发给主机。
unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let pass = || unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) };
    if code != HC_ACTION as i32 {
        return pass();
    }
    let Some(shared) = current() else {
        return pass();
    };
    if !shared.is_streaming() || shared.menu_open.load(Ordering::Relaxed) {
        return pass();
    }
    if unsafe { GetForegroundWindow() } != shared.hwnd() {
        return pass();
    }
    let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
    let down = info.flags & LLKHF_UP == 0;
    let scan = info.scanCode as u16;
    let extended = info.flags & LLKHF_EXTENDED != 0 && scan != 0x36;
    let Some(&hid) = shared.scan_to_hid.get(&(scan, extended)) else {
        return pass();
    };

    let chord = {
        let pressed = shared.pressed.lock().unwrap();
        let any = |a: u16, b: u16| pressed.contains(&a) || pressed.contains(&b);
        any(0xE0, 0xE4) && any(0xE1, 0xE5) && any(0xE2, 0xE6)
    };
    let is_modifier = (0xE0..=0xE7).contains(&hid);
    if chord && matches!(hid, HID_Z | HID_F | HID_Q) {
        if down {
            match hid {
                HID_Z => shared.set_control(!shared.control.load(Ordering::Relaxed)),
                HID_F => shared.toggle_fullscreen(),
                _ => {
                    shared.push_action(UiAction::Quit);
                    shared.push_window_event(SessionWindowEvent::CancelOrClose);
                }
            }
        }
        return 1;
    }
    let control = shared.control.load(Ordering::Relaxed);
    if is_modifier || control {
        let mut pressed = shared.pressed.lock().unwrap();
        if down {
            pressed.insert(hid);
        } else {
            pressed.remove(&hid);
        }
    }
    if !control {
        return pass();
    }
    shared.send(InputEvent::Key { hid, down });
    1
}

fn ui_thread(shared: Arc<Shared>, title: String, ready: std::sync::mpsc::Sender<Result<(), String>>) {
    unsafe {
        let hinstance = GetModuleHandleW(null());
        let main_cls = wide("GgycClientWindow");
        let tb_cls = wide("GgycToolbarOverlay");
        let st_cls = wide("GgycStatsOverlay");

        let big_icon = LoadImageW(
            hinstance,
            1 as *const u16,
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        ) as HICON;
        let sm_icon = LoadImageW(
            hinstance,
            1 as *const u16,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR | LR_SHARED,
        ) as HICON;

        RegisterClassW(&WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            hIcon: big_icon,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: GetStockObject(BLACK_BRUSH),
            lpszClassName: main_cls.as_ptr(),
            ..std::mem::zeroed()
        });
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(toolbar_proc),
            hInstance: hinstance,
            hCursor: LoadCursorW(null_mut(), IDC_HAND),
            lpszClassName: tb_cls.as_ptr(),
            ..std::mem::zeroed()
        });
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(stats_proc),
            hInstance: hinstance,
            hCursor: LoadCursorW(null_mut(), IDC_HAND),
            lpszClassName: st_cls.as_ptr(),
            ..std::mem::zeroed()
        });

        let mut rc = RECT { left: 0, top: 0, right: 1280, bottom: 720 };
        AdjustWindowRect(&mut rc, WS_OVERLAPPEDWINDOW, 0);
        let hwnd = CreateWindowExW(
            0,
            main_cls.as_ptr(),
            wide(&title).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rc.right - rc.left,
            rc.bottom - rc.top,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        );
        if hwnd.is_null() {
            let _ = ready.send(Err("创建会话窗口失败".into()));
            return;
        }
        if !big_icon.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG as WPARAM, big_icon as LPARAM);
        }
        if !sm_icon.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL as WPARAM, sm_icon as LPARAM);
        }
        shared.hwnd.store(hwnd as usize, Ordering::Relaxed);

        let tb_hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            tb_cls.as_ptr(),
            wide("GGYC Toolbar").as_ptr(),
            WS_POPUP,
            0,
            0,
            1280,
            TOOLBAR_HEIGHT,
            hwnd,
            null_mut(),
            hinstance,
            null(),
        );
        if !tb_hwnd.is_null() {
            SetLayeredWindowAttributes(tb_hwnd, 0, 236, LWA_ALPHA);
            shared.toolbar_hwnd.store(tb_hwnd as usize, Ordering::Relaxed);
        }

        let st_hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            st_cls.as_ptr(),
            wide("GGYC Stats").as_ptr(),
            WS_POPUP,
            0,
            0,
            STATS_COMPACT_W,
            STATS_COMPACT_H,
            hwnd,
            null_mut(),
            hinstance,
            null(),
        );
        if !st_hwnd.is_null() {
            SetLayeredWindowAttributes(st_hwnd, 0, 238, LWA_ALPHA);
            shared.stats_hwnd.store(st_hwnd as usize, Ordering::Relaxed);
        }

        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), hinstance, 0);
        SetTimer(hwnd, CHILD_TIMER, 300, None);
        SetTimer(hwnd, OVERLAY_TIMER, 60, None);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        shared.sync_overlays();
        let _ = ready.send(Ok(()));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if !hook.is_null() {
            UnhookWindowsHookEx(hook);
        }
        UnregisterClassW(main_cls.as_ptr(), hinstance);
        UnregisterClassW(tb_cls.as_ptr(), hinstance);
        UnregisterClassW(st_cls.as_ptr(), hinstance);
    }
}

/// 可复用的 Windows 会话窗口句柄：先以连接进度页打开，连上后挂载 [`WinVideoSink`]，
/// 断线或失败时在同一个窗口内展示重连/失败诊断页。
pub struct WinSessionHandle {
    shared: Arc<Shared>,
    ui: Option<JoinHandle<()>>,
    closed: bool,
}

impl WinSessionHandle {
    pub fn open(device_name: &str, control: bool, audio_enabled: bool, initial_stage: SessionStage) -> Result<Self> {
        let mut scan_to_hid = HashMap::new();
        for hid in 0x04u16..=0xE7 {
            if let Some(key) = hid_to_win_scancode(hid) {
                scan_to_hid.entry(key).or_insert(hid);
            }
        }
        let title = format!("GG远程 — {device_name}");
        let shared = Arc::new(Shared {
            hwnd: AtomicUsize::new(0),
            toolbar_hwnd: AtomicUsize::new(0),
            stats_hwnd: AtomicUsize::new(0),
            device_name: device_name.to_string(),
            input_tx: Mutex::new(None),
            actions: Mutex::new(VecDeque::new()),
            window_events: Mutex::new(VecDeque::new()),
            stage: Mutex::new(initial_stage),
            hud: Mutex::new(None),
            control: AtomicBool::new(control),
            audio_enabled: AtomicBool::new(audio_enabled),
            toolbar_pinned: AtomicBool::new(false),
            toolbar_visible: AtomicBool::new(false),
            stats_expanded: AtomicBool::new(false),
            menu_open: AtomicBool::new(false),
            video_w: AtomicU32::new(0),
            video_h: AtomicU32::new(0),
            cursor_src: Mutex::new(None),
            hcursor: AtomicUsize::new(0),
            system_cursor: AtomicUsize::new(0),
            cursor_visible: AtomicBool::new(true),
            title: Mutex::new(title.clone()),
            pressed: Mutex::new(HashSet::new()),
            windowed: Mutex::new(None),
            scan_to_hid,
            main_hits: Mutex::new(Vec::new()),
            main_hover: Mutex::new(None),
            toolbar_hits: Mutex::new(Vec::new()),
            toolbar_hover: Mutex::new(None),
            toast: Mutex::new(None),
            copied_until: Mutex::new(None),
            peek_until: Mutex::new(None),
            leave_since: Mutex::new(None),
        });
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(shared.clone());

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (thread_shared, thread_title) = (shared.clone(), title);
        let ui = std::thread::Builder::new()
            .name("ggyc-win-ui".into())
            .spawn(move || ui_thread(thread_shared, thread_title, ready_tx))
            .context("创建会话窗口线程失败")?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => bail!(err),
            Err(_) => bail!("会话窗口线程意外退出"),
        }
        Ok(Self { shared, ui: Some(ui), closed: false })
    }

    pub fn set_stage(&self, stage: SessionStage) {
        let becoming_streaming = matches!(stage, SessionStage::Streaming);
        *self.shared.stage.lock().unwrap() = stage;
        if becoming_streaming {
            // 刚出画面时把顶部工具条轻展 2.5 秒提示位置，随后自动收起
            *self.shared.peek_until.lock().unwrap() = Some(Instant::now() + Duration::from_millis(2500));
            self.shared.toolbar_visible.store(true, Ordering::Relaxed);
        } else {
            self.shared.release_all();
            self.shared.toolbar_visible.store(false, Ordering::Relaxed);
        }
        self.shared.request_overlay_refresh();
    }

    pub fn set_connecting(&self, step: ConnectStep, round: Option<(u32, u32)>, detail: impl Into<String>) {
        self.set_stage(SessionStage::Connecting { step, round, detail: detail.into() });
    }

    pub fn set_reconnecting(&self, round: u32, max: u32, detail: impl Into<String>) {
        self.set_stage(SessionStage::Reconnecting { round, max, detail: detail.into() });
    }

    pub fn set_failed(&self, reason: impl Into<String>, diagnostics: impl Into<String>) {
        self.set_stage(SessionStage::Failed {
            reason: reason.into(),
            diagnostics: diagnostics.into(),
        });
    }

    pub fn poll_event(&self) -> Option<SessionWindowEvent> {
        self.shared.window_events.lock().unwrap().pop_front()
    }

    /// 绑定一个 [`WinVideoSink`] 到当前窗口以开始视频解码与渲染（窗口本身保持打开）。
    pub fn attach_sink(&self) -> Result<WinVideoSink> {
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        *self.shared.input_tx.lock().unwrap() = Some(input_tx);
        self.shared.actions.lock().unwrap().clear();
        let control = self.shared.control.load(Ordering::Relaxed);
        self.shared.push_action(UiAction::SetControl(control));
        self.set_stage(SessionStage::Streaming);

        let mut sink = WinVideoSink {
            shared: self.shared.clone(),
            owned_window: None,
            chain: None,
            pending_push: Arc::new(Mutex::new(HashMap::new())),
            decoded_samples: Arc::new(Mutex::new(VecDeque::new())),
            keyframe_needed: false,
            backlog_resets: 0,
            input_rx: Some(input_rx),
            audio: None,
            audio_failed: false,
            title_at: None,
            finished: false,
        };
        sink.chain = Some(sink.build_chain(Codec::H264)?);
        Ok(sink)
    }

    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let hwnd = self.shared.hwnd();
        if !hwnd.is_null() {
            unsafe { PostMessageW(hwnd, WM_APP_QUIT, 0, 0) };
        }
        if let Some(ui) = self.ui.take() {
            let _ = ui.join();
        }
        let old = self.shared.hcursor.swap(0, Ordering::Relaxed);
        if old != 0 {
            unsafe { DestroyIcon(old as HICON) };
        }
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl Drop for WinSessionHandle {
    fn drop(&mut self) {
        self.close();
    }
}

fn sink_tail() -> &'static str {
    const QUEUE: &str = "queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream";
    let want_d3d11 = std::env::var("GGYC_WIN_SINK").is_ok_and(|v| v.eq_ignore_ascii_case("d3d11"));
    let has = |name: &str| gst::ElementFactory::find(name).is_some();
    static D3D12: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    static D3D11: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if !want_d3d11 && has("d3d12videosink") && has("d3d11download") {
        D3D12.get_or_init(|| format!("d3d11download ! video/x-raw ! {QUEUE} ! d3d12videosink name=vsink sync=false"))
    } else {
        D3D11.get_or_init(|| {
            format!("{QUEUE} ! d3d11videosink name=vsink sync=false enable-navigation-events=false")
        })
    }
}

const MAX_DECODE_BACKLOG: usize = 24;
const MAX_DECODE_WAIT: Duration = Duration::from_millis(400);

fn decode_elements(codec: Codec) -> Option<(&'static str, &'static str, &'static str, &'static str)> {
    match codec {
        Codec::H264 => Some(("video/x-h264", "h264parse", "d3d11h264dec", "compliance=flexible")),
        Codec::Hevc => Some(("video/x-h265", "h265parse", "d3d11h265dec", "")),
        _ => None,
    }
}

struct Chain {
    codec: Codec,
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
}

impl Drop for Chain {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

struct AudioPlayback {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
}

impl AudioPlayback {
    fn new() -> Result<Self> {
        let desc = "appsrc name=src is-live=true format=time do-timestamp=true max-buffers=4 leaky-type=downstream \
                    caps=\"audio/x-opus,rate=48000,channels=2,channel-mapping-family=0\" ! \
                    opusdec plc=true ! audioconvert ! audioresample ! \
                    wasapi2sink low-latency=true sync=false buffer-time=40000 latency-time=10000";
        let pipeline = gst::parse::launch(desc)
            .context("创建声音播放管线失败")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("launch 结果不是 GstPipeline"))?;
        let appsrc = pipeline
            .by_name("src")
            .context("找不到音频 appsrc")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow::anyhow!("src 不是 AppSrc"))?;
        pipeline.set_state(gst::State::Playing).context("启动声音播放失败")?;
        Ok(Self { pipeline, appsrc })
    }

    fn push(&self, payload: &[u8]) -> Result<()> {
        if let Some(bus) = self.pipeline.bus()
            && let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
            && let gst::MessageView::Error(e) = msg.view()
        {
            bail!("声音播放出错: {}", e.error());
        }
        self.appsrc
            .push_buffer(gst::Buffer::from_slice(payload.to_vec()))
            .map_err(|e| anyhow::anyhow!("音频 push_buffer 失败: {e:?}"))?;
        Ok(())
    }
}

impl Drop for AudioPlayback {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

type Pending = Arc<Mutex<HashMap<u64, (u32, u64, Instant)>>>;

pub struct WinVideoSink {
    shared: Arc<Shared>,
    /// 由 `WinVideoSink::new`（CLI 路径）自建窗口时持有；由 `WinSessionHandle::attach_sink` 挂载时为 `None`。
    owned_window: Option<WinSessionHandle>,
    chain: Option<Chain>,
    pending_push: Pending,
    decoded_samples: Arc<Mutex<VecDeque<DecodeSample>>>,
    keyframe_needed: bool,
    backlog_resets: u32,
    input_rx: Option<mpsc::UnboundedReceiver<InputEvent>>,
    audio: Option<AudioPlayback>,
    audio_failed: bool,
    title_at: Option<Instant>,
    finished: bool,
}

impl WinVideoSink {
    /// CLI 模式入口：直接以串流态打开窗口并挂载解码管线。
    pub fn new(title: &str, control: bool) -> Result<Self> {
        let handle = WinSessionHandle::open(title, control, true, SessionStage::Streaming)?;
        let mut sink = handle.attach_sink()?;
        sink.owned_window = Some(handle);
        Ok(sink)
    }

    fn build_chain(&self, codec: Codec) -> Result<Chain> {
        let (media, parser, dec, dec_props) =
            decode_elements(codec).with_context(|| format!("Windows 端不支持解码 {codec}"))?;
        let tail = sink_tail();
        let desc = format!(
            "appsrc name=src is-live=true format=time \
             caps=\"{media},stream-format=byte-stream,alignment=au\" ! \
             {parser} ! {dec} name=decoder {dec_props} ! {tail}"
        );
        let pipeline = gst::parse::launch(&desc)
            .with_context(|| format!("创建 Windows 播放管线失败: {desc}"))?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("播放管线不是 GstPipeline"))?;
        let appsrc = pipeline
            .by_name("src")
            .context("找不到 appsrc")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow::anyhow!("src 不是 AppSrc"))?;
        let vsink = pipeline.by_name("vsink").context("找不到视频输出元素")?;
        let overlay = vsink
            .dynamic_cast::<gstreamer_video::VideoOverlay>()
            .map_err(|_| anyhow::anyhow!("视频输出元素不支持嵌入窗口"))?;
        unsafe { overlay.set_window_handle(self.shared.hwnd.load(Ordering::Relaxed)) };

        let decoder = pipeline.by_name("decoder").context("找不到解码器")?;
        let pad = decoder.static_pad("src").context("解码器没有输出口")?;
        let (pending, samples, shared) =
            (self.pending_push.clone(), self.decoded_samples.clone(), self.shared.clone());
        pad.add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_pad, info| {
                match &info.data {
                    Some(gst::PadProbeData::Buffer(buf)) => {
                        let decoded_at = Instant::now();
                        let pts_ns = buf.pts().map(|p| p.nseconds()).unwrap_or(0);
                        let done = {
                            let mut map = pending.lock().unwrap();
                            let done = map.remove(&pts_ns);
                            if let Some((frame_id, _, _)) = done {
                                map.retain(|_, v| v.0 > frame_id);
                            }
                            done
                        };
                        if let Some((frame_id, capture_ts_us, pushed_at)) = done {
                            samples.lock().unwrap().push_back(DecodeSample {
                                frame_id,
                                capture_ts_us,
                                decode_ms: decoded_at.saturating_duration_since(pushed_at).as_secs_f64()
                                    * 1000.0,
                                decoded_at,
                            });
                        }
                    }
                    Some(gst::PadProbeData::Event(ev)) => {
                        if let gst::EventView::Caps(caps) = ev.view()
                            && let Some(s) = caps.caps().structure(0)
                            && let (Ok(w), Ok(h)) = (s.get::<i32>("width"), s.get::<i32>("height"))
                        {
                            diag::log!("win-client: 解码器输出尺寸 {w}x{h}");
                            shared.video_w.store(w.max(0) as u32, Ordering::Relaxed);
                            shared.video_h.store(h.max(0) as u32, Ordering::Relaxed);
                            unsafe { PostMessageW(shared.hwnd(), WM_APP_CURSOR, 0, 0) };
                        }
                    }
                    _ => {}
                }
                gst::PadProbeReturn::Ok
            },
        );

        pipeline.set_state(gst::State::Playing).context("启动 Windows 播放管线失败")?;
        diag::log!("win-client: 播放管线已启动：{desc}");
        Ok(Chain { codec, pipeline, appsrc })
    }
}

impl VideoSink for WinVideoSink {
    fn supported_codecs(&self) -> Vec<Codec> {
        [Codec::H264, Codec::Hevc]
            .into_iter()
            .filter(|c| {
                decode_elements(*c).is_some_and(|(_, parser, dec, _)| {
                    gst::ElementFactory::find(parser).is_some() && gst::ElementFactory::find(dec).is_some()
                })
            })
            .collect()
    }

    fn push_encoded(&mut self, frame: &CompletedFrame) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        if self.chain.as_ref().is_none_or(|c| c.codec != frame.codec) {
            if !frame.is_keyframe {
                self.keyframe_needed = true;
                return Ok(());
            }
            self.chain = None;
            self.chain = Some(self.build_chain(frame.codec)?);
        }
        let (backlog, oldest_wait) = {
            let map = self.pending_push.lock().unwrap();
            let oldest = map.values().map(|v| v.2).min();
            (map.len(), oldest.map_or(Duration::ZERO, |t| t.elapsed()))
        };
        if backlog > MAX_DECODE_BACKLOG && oldest_wait > MAX_DECODE_WAIT {
            self.backlog_resets += 1;
            diag::warn!(
                "client: 解码积压了 {backlog} 帧，清空后等关键帧重新开始（第 {} 次）",
                self.backlog_resets
            );
            self.pending_push.lock().unwrap().clear();
            self.chain = None;
            self.keyframe_needed = true;
            return Ok(());
        }
        let chain = self.chain.as_ref().expect("上面刚建好");
        if let Some(bus) = chain.pipeline.bus()
            && let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
            && let gst::MessageView::Error(e) = msg.view()
        {
            let src = e.src().map(|s| s.name().to_string()).unwrap_or_default();
            bail!("Windows 播放管线出错 [{src}]: {}", e.error());
        }
        let pts_ns = u64::from(frame.frame_id) * 1_000_000;
        {
            let mut map = self.pending_push.lock().unwrap();
            map.insert(pts_ns, (frame.frame_id, frame.capture_ts_us, Instant::now()));
        }
        let mut buf = gst::Buffer::from_mut_slice(frame.payload.to_vec());
        {
            let buf_ref = buf.get_mut().unwrap();
            buf_ref.set_pts(gst::ClockTime::from_nseconds(pts_ns));
            buf_ref.set_flags(gst::BufferFlags::MARKER);
        }
        chain
            .appsrc
            .push_buffer(buf)
            .map_err(|e| anyhow::anyhow!("appsrc push_buffer failed: {e:?}"))?;
        Ok(())
    }

    fn drain_decode_samples(&mut self) -> Vec<DecodeSample> {
        self.decoded_samples.lock().unwrap().drain(..).collect()
    }

    fn update_hud(&mut self, hud: &HudSnapshot) {
        self.shared.audio_enabled.store(hud.audio_enabled, Ordering::Relaxed);
        *self.shared.hud.lock().unwrap() = Some(hud.clone());
        self.shared.request_overlay_refresh();

        if self.title_at.is_some_and(|t| t.elapsed().as_millis() < 500) {
            return;
        }
        self.title_at = Some(Instant::now());
        let ms = |v: Option<f64>| v.map_or("-".to_string(), |v| format!("{v:.1}"));
        let control = if self.shared.control.load(Ordering::Relaxed) { "控制中" } else { "仅观看" };
        let title = format!(
            "GGYC — {}  {}  RTT {} ms  {:.1} Mbps  {control}",
            self.shared.device_name,
            hud.profile_label,
            ms(hud.rtt_ms),
            hud.rx_mbps,
        );
        *self.shared.title.lock().unwrap() = title;
        unsafe { PostMessageW(self.shared.hwnd(), WM_APP_TITLE, 0, 0) };
    }

    fn poll_ui_action(&mut self) -> Option<UiAction> {
        self.shared.actions.lock().unwrap().pop_front()
    }

    fn take_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_needed)
    }

    fn take_input_events(&mut self) -> Option<mpsc::UnboundedReceiver<InputEvent>> {
        self.input_rx.take()
    }

    fn push_audio(&mut self, _seq: u32, payload: &[u8]) {
        if self.audio_failed || self.finished || !self.shared.audio_enabled.load(Ordering::Relaxed) {
            return;
        }
        if self.audio.is_none() {
            match AudioPlayback::new() {
                Ok(playback) => {
                    diag::log!("win-client: 声音播放已启动");
                    self.audio = Some(playback)
                }
                Err(err) => {
                    diag::warn!("client: {err:#}，本次会话没有声音");
                    self.audio_failed = true;
                    return;
                }
            }
        }
        if let Some(playback) = &self.audio
            && let Err(err) = playback.push(payload)
        {
            diag::warn!("client: {err:#}，停止播放声音");
            self.audio = None;
            self.audio_failed = true;
        }
    }

    fn set_remote_cursor(&mut self, shape: &CursorShape, source_width_px: u32) {
        if !shape.is_valid() {
            return;
        }
        *self.shared.cursor_src.lock().unwrap() = Some((shape.clone(), source_width_px));
        unsafe { PostMessageW(self.shared.hwnd(), WM_APP_CURSOR, 0, 0) };
    }

    fn set_remote_cursor_visible(&mut self, visible: bool) {
        self.shared.cursor_visible.store(visible, Ordering::Relaxed);
        refresh_cursor(&self.shared);
    }

    fn finish(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.audio = None;
        self.chain = None;
        *self.shared.input_tx.lock().unwrap() = None;
        if let Some(mut win) = self.owned_window.take() {
            win.close();
        }
        Ok(())
    }
}

impl Drop for WinVideoSink {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}
