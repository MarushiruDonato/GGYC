//! Windows 控制端：窗口、D3D11 硬解上屏、键鼠采集、远端光标和声音播放。
//!
//! - 画面：`appsrc ! 解析 ! d3d11h264dec / d3d11h265dec ! d3d11videosink`，渲染到本模块创建的窗口里。
//! - 键盘：低级键盘钩子（窗口在前台且开着"控制"时才拦截），所以 Win 键、Alt+Tab 也会发给主机。
//!   按扫描码换成 USB HID 键码，对应物理按键。
//! - 鼠标：窗口消息。位置换算成视频画面内的归一化坐标（去掉窗口里的黑边）。
//! - 光标：控制时主机不把光标画进视频，本机把系统光标换成主机光标的图像。
//! - 声音：`appsrc ! opusdec ! wasapi2sink`。
//!
//! 窗口里的快捷键（都是 Ctrl+Alt+Shift 加一个键）：Z 开关控制，F 切换全屏，Q 退出。

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::Instant,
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
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, CreateBitmap, CreateDIBSection,
        DIB_RGB_COLORS, DeleteObject, GetMonitorInfoW, GetStockObject, MONITOR_DEFAULTTONEAREST,
        MONITORINFO, MonitorFromWindow,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, ReleaseCapture, SetCapture},
        WindowsAndMessaging::*,
    },
};

const WM_APP_QUIT: u32 = WM_APP + 1;
const WM_APP_CURSOR: u32 = WM_APP + 2;
const WM_APP_TITLE: u32 = WM_APP + 3;
const CHILD_TIMER: usize = 1;

const HID_Z: u16 = 0x1D;
const HID_F: u16 = 0x09;
const HID_Q: u16 = 0x14;

/// 窗口线程和会话线程共用的状态。
struct Shared {
    hwnd: AtomicUsize,
    input_tx: mpsc::UnboundedSender<InputEvent>,
    actions: Mutex<VecDeque<UiAction>>,
    control: AtomicBool,
    video_w: AtomicU32,
    video_h: AtomicU32,
    /// 主机光标的原图和被串流显示器的像素宽度（窗口大小变了要重新缩放）
    cursor_src: Mutex<Option<(CursorShape, u32)>>,
    hcursor: AtomicUsize,
    /// 主机显示的是系统标准光标时，这里是本机同一个标准光标的句柄（系统共享的，不能销毁）；否则为 0
    system_cursor: AtomicUsize,
    cursor_visible: AtomicBool,
    title: Mutex<String>,
    pressed: Mutex<HashSet<u16>>,
    /// 进全屏前的窗口样式和位置
    windowed: Mutex<Option<(isize, RECT)>>,
    scan_to_hid: HashMap<(u16, bool), u16>,
}

/// 窗口过程和键盘钩子是全局回调，只能从这里拿到状态。同一时间只有一个窗口。
static CURRENT: Mutex<Option<Arc<Shared>>> = Mutex::new(None);

fn current() -> Option<Arc<Shared>> {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

impl Shared {
    fn hwnd(&self) -> HWND {
        self.hwnd.load(Ordering::Relaxed) as HWND
    }

    fn send(&self, ev: InputEvent) {
        let _ = self.input_tx.send(ev);
    }

    fn push_action(&self, action: UiAction) {
        self.actions.lock().unwrap().push_back(action);
    }

    fn release_all(&self) {
        let mut pressed = self.pressed.lock().unwrap();
        if !pressed.is_empty() {
            pressed.clear();
        }
        self.send(InputEvent::ReleaseAll);
    }

    /// 视频画面在窗口客户区里的位置：(左, 上, 宽, 高)。画面按比例缩放后居中。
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
    }

    /// 按当前窗口里的画面大小重新生成光标。只能在窗口线程调用。
    fn rebuild_cursor(&self) {
        let new_cursor = {
            let src = self.cursor_src.lock().unwrap();
            // 主机上是系统标准光标：直接用本机系统里的同一个，那是按本机分辨率画好的，最清楚
            let system = src.as_ref().and_then(|(shape, _)| shape.system);
            let system = if std::env::var_os("GGYC_BITMAP_CURSOR").is_some() { None } else { system };
            self.system_cursor
                .store(system.map_or(0, |which| crate::cursor::system_cursor_handle(which) as usize), Ordering::Relaxed);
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

/// 鼠标在窗口客户区里时，立刻按最新状态重设光标。
fn refresh_cursor(shared: &Shared) {
    unsafe {
        let mut pt: POINT = std::mem::zeroed();
        if GetCursorPos(&mut pt) != 0 && WindowFromPoint(pt) == shared.hwnd() {
            PostMessageW(shared.hwnd(), WM_SETCURSOR, shared.hwnd() as WPARAM, HTCLIENT as LPARAM);
        }
    }
}

/// 把主机光标图像缩放 `scale` 倍后做成系统光标。失败返回 0。
fn make_cursor(shape: &CursorShape, scale: f64) -> usize {
    if !shape.is_valid() {
        return 0;
    }
    let (sw, sh) = (usize::from(shape.width), usize::from(shape.height));
    let dw = ((sw as f64 * scale).round() as usize).clamp(1, 256);
    let dh = ((sh as f64 * scale).round() as usize).clamp(1, 256);
    // 双线性缩放。先预乘透明度再插值，否则透明像素的颜色会渗进边缘。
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
            biHeight: -(dh as i32), // 负数表示自上而下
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

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(shared) = current() else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    let control = shared.control.load(Ordering::Relaxed);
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
            return 0;
        }
        WM_APP_QUIT => {
            unsafe { DestroyWindow(hwnd) };
            return 0;
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        WM_TIMER if wparam == CHILD_TIMER => {
            // 视频输出元素会在窗口里建一个子窗口来画画面。把它设成不可用，
            // 鼠标消息就会落到本窗口上。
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
        WM_SIZE => {
            unsafe { PostMessageW(hwnd, WM_APP_CURSOR, 0, 0) };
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
            if control {
                shared.send_mouse_move(lparam);
            }
            return 0;
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            button(MouseButton::Left, true);
            return 0;
        }
        WM_LBUTTONUP => {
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
            let which = if (wparam >> 16) & 0xFFFF == 1 { MouseButton::Back } else { MouseButton::Forward };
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

/// 低级键盘钩子：窗口在前台时把按键发给主机并拦下，不让本机处理。
unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let pass = || unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) };
    if code != HC_ACTION as i32 {
        return pass();
    }
    let Some(shared) = current() else {
        return pass();
    };
    if unsafe { GetForegroundWindow() } != shared.hwnd() {
        return pass();
    }
    let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
    let down = info.flags & LLKHF_UP == 0;
    let scan = info.scanCode as u16;
    // 右 Shift 在钩子里带着"扩展键"标记，但它的扫描码本身不是扩展的
    let extended = info.flags & LLKHF_EXTENDED != 0 && scan != 0x36;
    let Some(&hid) = shared.scan_to_hid.get(&(scan, extended)) else {
        return pass();
    };

    let chord = {
        let pressed = shared.pressed.lock().unwrap();
        let any = |a: u16, b: u16| pressed.contains(&a) || pressed.contains(&b);
        any(0xE0, 0xE4) && any(0xE1, 0xE5) && any(0xE2, 0xE6)
    };
    // 修饰键的状态要一直跟踪（不控制时也要），本地快捷键才认得出来
    let is_modifier = (0xE0..=0xE7).contains(&hid);
    if chord && matches!(hid, HID_Z | HID_F | HID_Q) {
        if down {
            match hid {
                HID_Z => shared.set_control(!shared.control.load(Ordering::Relaxed)),
                HID_F => shared.toggle_fullscreen(),
                _ => shared.push_action(UiAction::Quit),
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
        let class_name = wide("GgycClientWindow");
        let class = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: GetStockObject(BLACK_BRUSH),
            lpszClassName: class_name.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&class);
        let mut rc = RECT { left: 0, top: 0, right: 1280, bottom: 720 };
        AdjustWindowRect(&mut rc, WS_OVERLAPPEDWINDOW, 0);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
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
            let _ = ready.send(Err("创建窗口失败".into()));
            return;
        }
        shared.hwnd.store(hwnd as usize, Ordering::Relaxed);
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), hinstance, 0);
        SetTimer(hwnd, CHILD_TIMER, 300, None);
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        let _ = ready.send(Ok(()));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if !hook.is_null() {
            UnhookWindowsHookEx(hook);
        }
        UnregisterClassW(class_name.as_ptr(), hinstance);
    }
}

/// 解码器之后到上屏的那一段管线。
///
/// 解码器和 `d3d11videosink` 共用同一个 D3D11 设备，设备同一时间只能被一方使用；上屏要等显示器刷新，
/// 等的时候占着设备，解码器每次刷新只能解一帧。主机发来的帧率只要略高于显示器刷新率，
/// 没解的帧就越积越多（公网实测：主机 63 帧/秒，对方显示器 60 Hz，延迟每秒涨 60 ms，一直涨到几秒）。
///
/// 所以默认把解码好的画面取回内存，交给用另一个设备（D3D12）的输出元素去显示：
/// 上屏再慢也挡不住解码。中间的队列只留最新一帧，来不及显示的直接丢。
/// 环境变量 `GGYC_WIN_SINK=d3d11` 可以换回旧路径（排查问题用）。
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

/// 没解完的帧超过这个数（60 帧/秒下约 0.4 秒）就放弃追赶：清空解码管线，从下一个关键帧重新开始。
const MAX_DECODE_BACKLOG: usize = 24;
/// 并且其中最早的一帧在解码器里等了超过这么久。
const MAX_DECODE_WAIT: std::time::Duration = std::time::Duration::from_millis(400);

/// (媒体类型, 解析器, 解码器, 解码器参数)
fn decode_elements(codec: Codec) -> Option<(&'static str, &'static str, &'static str, &'static str)> {
    match codec {
        // compliance=flexible：解完一帧立刻输出。默认设置会按规范多留一帧等重排（实测解码耗时正好多一帧，16.7 ms），
        // 主机的码流没有 B 帧，不需要等。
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
        // 声音宁可断一下也不能越积越晚：入口队列最多留 4 帧（40 ms），满了丢旧的；
        // 声卡缓冲从默认的 200 ms 减到 40 ms（不同步播放时这个缓冲填了多少就延迟多少）。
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
    ui: Option<JoinHandle<()>>,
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
    /// `control`：启动后是否立刻把键鼠转发给主机（之后可用 Ctrl+Alt+Shift+Z 切换）。
    pub fn new(title: &str, control: bool) -> Result<Self> {
        let mut scan_to_hid = HashMap::new();
        for hid in 0x04u16..=0xE7 {
            if let Some(key) = hid_to_win_scancode(hid) {
                scan_to_hid.entry(key).or_insert(hid);
            }
        }
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            hwnd: AtomicUsize::new(0),
            input_tx,
            actions: Mutex::new(VecDeque::from([UiAction::SetControl(control)])),
            control: AtomicBool::new(control),
            video_w: AtomicU32::new(0),
            video_h: AtomicU32::new(0),
            cursor_src: Mutex::new(None),
            hcursor: AtomicUsize::new(0),
            system_cursor: AtomicUsize::new(0),
            cursor_visible: AtomicBool::new(true),
            title: Mutex::new(title.to_string()),
            pressed: Mutex::new(HashSet::new()),
            windowed: Mutex::new(None),
            scan_to_hid,
        });
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(shared.clone());

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (thread_shared, thread_title) = (shared.clone(), title.to_string());
        let ui = std::thread::Builder::new()
            .name("ggyc-win-ui".into())
            .spawn(move || ui_thread(thread_shared, thread_title, ready_tx))
            .context("创建窗口线程失败")?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => bail!(err),
            Err(_) => bail!("窗口线程意外退出"),
        }

        let mut sink = Self {
            shared,
            ui: Some(ui),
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
        // 先按默认的 H.264 建好，尽早暴露环境问题
        sink.chain = Some(sink.build_chain(Codec::H264)?);
        Ok(sink)
    }

    fn build_chain(&self, codec: Codec) -> Result<Chain> {
        // 解码器和上屏之间放一个只留最新一帧的队列：上屏要等显示器刷新，开头卡一下或显示器刷新率
        // 不高于帧率时，解码好的帧会排队，延迟只增不减（实测开头积压到几千毫秒，要很久才排空）。
        // 来不及显示的帧直接丢掉，解码器永远不被堵住。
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

        // 解码器出口：记录每帧的解码完成时间，并从格式协商里取画面尺寸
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
                            // 解码器按顺序输出：比这一帧更早却没出来的（例如开头等关键帧时被丢的）不会再出来了，
                            // 一并清掉，剩下的条数才是真正还没解的帧数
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
            // 新格式的第一帧必须是关键帧，否则没法开始解码
            if !frame.is_keyframe {
                self.keyframe_needed = true;
                return Ok(());
            }
            self.chain = None;
            self.chain = Some(self.build_chain(frame.codec)?);
        }
        // 保险：不管什么原因，解码跟不上导致积压时，延迟不能无限涨。
        // 压缩帧互相依赖，不能挑着丢，只能整条重来：丢掉管线，等下一个关键帧。
        // 既看帧数也看时间：网络上晚到的一批帧会一次性涌进来，帧数一下子很多，但解码器几毫秒就能解完，
        // 不算积压（公网实测被这个误判清空过三次，每次都要重新等关键帧）。只有最早那一帧也确实等了很久才算。
        let (backlog, oldest_wait) = {
            let map = self.pending_push.lock().unwrap();
            let oldest = map.values().map(|v| v.2).min();
            (map.len(), oldest.map_or(std::time::Duration::ZERO, |t| t.elapsed()))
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
        // 没有画面内的浮层，把关键数字写在标题栏上，每半秒更新一次
        if self.title_at.is_some_and(|t| t.elapsed().as_millis() < 500) {
            return;
        }
        self.title_at = Some(Instant::now());
        let ms = |v: Option<f64>| v.map_or("-".to_string(), |v| format!("{v:.1}"));
        let control = if self.shared.control.load(Ordering::Relaxed) { "控制中" } else { "仅观看" };
        let title = format!(
            "GGYC  {}  采集到解码 {} ms  往返 {} ms  {:.1} Mbps  丢包 {}%  {control}  [Ctrl+Alt+Shift+ Z 控制 / F 全屏 / Q 退出]",
            hud.profile_label,
            ms(hud.capture_to_decode_ms),
            ms(hud.rtt_ms),
            hud.rx_mbps,
            ms(hud.net_loss_pct),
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
        if self.audio_failed || self.finished {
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
        unsafe { PostMessageW(self.shared.hwnd(), WM_APP_QUIT, 0, 0) };
        if let Some(ui) = self.ui.take() {
            let _ = ui.join();
        }
        let old = self.shared.hcursor.swap(0, Ordering::Relaxed);
        if old != 0 {
            unsafe { DestroyIcon(old as HICON) };
        }
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Ok(())
    }
}

impl Drop for WinVideoSink {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}
