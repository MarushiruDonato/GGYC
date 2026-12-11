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
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app as gst_app;
use gstreamer_video::prelude::*;
use stream_client::{DecodeSample, HudSnapshot, UiAction, VideoSink};
use stream_proto::{VideoProfile, 
    Codec, CompletedFrame, CursorShape, InputEvent, MouseButton, input::hid_to_win_scancode,
};
use tokio::sync::mpsc;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, BeginPaint, ClientToScreen,
        CreateBitmap, CreateDIBSection, DIB_RGB_COLORS, DeleteObject, EndPaint, GetMonitorInfoW,
        GetStockObject, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        PAINTSTRUCT, ScreenToClient,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{
            EnableWindow, GetCapture, IsWindowEnabled, ReleaseCapture, SetCapture, TME_LEAVE,
            TRACKMOUSEEVENT, TrackMouseEvent,
        },
        WindowsAndMessaging::*,
    },
};

use crate::layered::{Backdrop, Composed, Content, compose, present_handle, render_content};
use crate::overlay::{
    CaptionButton, caption_buttons, caption_height, paint_caption, window_scale,
    ConnectStep, HitRect, MainButtonKind, STATS_COMPACT_H, STATS_COMPACT_W, SessionStage,
    SessionWindowEvent, TOOLBAR_HEIGHT, ToolbarDrawInfo, ToolbarItemKind, copy_text_to_clipboard,
    paint_stage_screen, paint_stats_badge, paint_toolbar, pt_in_rect, show_quality_menu, show_stats_menu, QualityChoice,
    StatsMode,
    show_special_keys_menu, sync_overlay_positions, update_toolbar_auto_visibility, wide, place_toolbar,
    toolbar_opacity, place_handle, handle_left, HANDLE_W,
};

/// 鼠标离开窗口（`TrackMouseEvent` 请求的通知）。windows-sys 没有把它放在已启用的模块里。
const WM_MOUSELEAVE: u32 = 0x02A3;
/// 状态角标的样子，本次运行里记住（下一次连接沿用）。默认详细。
static LAST_STATS_MODE: AtomicU8 = AtomicU8::new(2);

/// 新会话窗口的角标样子：本次运行里上次选的；还没选过时看测试用的环境变量
/// `GGYC_STATS_MODE`（detailed / compact / hidden），默认详细。
fn initial_stats_mode() -> StatsMode {
    static FROM_ENV: std::sync::Once = std::sync::Once::new();
    FROM_ENV.call_once(|| {
        let mode = match std::env::var("GGYC_STATS_MODE").unwrap_or_default().to_ascii_lowercase().as_str() {
            "compact" => StatsMode::Compact,
            "hidden" => StatsMode::Hidden,
            _ => StatsMode::Detailed,
        };
        LAST_STATS_MODE.store(mode.to_u8(), Ordering::Relaxed);
    });
    StatsMode::from_u8(LAST_STATS_MODE.load(Ordering::Relaxed))
}

const WM_APP_QUIT: u32 = WM_APP + 1;
const WM_APP_CURSOR: u32 = WM_APP + 2;
const WM_APP_TITLE: u32 = WM_APP + 3;
const WM_APP_REFRESH_OVERLAYS: u32 = WM_APP + 4;
/// 键盘钩子线程识别到快捷键后，交给界面线程去做（wparam 是 HOTKEY_*）。
const WM_APP_HOTKEY: u32 = WM_APP + 5;
/// 后台绘制线程合成好了工具条 / 状态角标的新一帧，交给窗口线程贴上去（`UpdateLayeredWindow`）。
const WM_APP_PRESENT: u32 = WM_APP + 6;
const HOTKEY_CONTROL: usize = 1;
const HOTKEY_FULLSCREEN: usize = 2;
const HOTKEY_QUIT: usize = 3;

const CHILD_TIMER: usize = 1;
const OVERLAY_TIMER: usize = 2;
/// 工具条滑入滑出动画的逐帧定时器，只在动画进行中开着。
const ANIM_TIMER: usize = 3;

/// 工具条滑出来、收回去各用多久。
const TOOLBAR_SHOW_MS: f32 = 220.0;
const TOOLBAR_HIDE_MS: f32 = 180.0;

/// 工具条滑入滑出的动画状态（像 macOS 程序坞自动隐藏那样）。
///
/// 内部按时间线性走（0 收起、1 出来），中途反向时从当前位置接着走，不跳；
/// 摆位置时套一条缓出曲线：滑出来是先快后慢，收回去正好反过来先慢后快。
struct ToolbarAnim {
    from: f32,
    target: bool,
    at: Instant,
}

impl ToolbarAnim {
    fn new() -> Self {
        Self { from: 0.0, target: false, at: Instant::now() }
    }

    fn linear(&self, now: Instant) -> f32 {
        let ms = now.saturating_duration_since(self.at).as_secs_f32() * 1000.0;
        if self.target {
            (self.from + ms / TOOLBAR_SHOW_MS).min(1.0)
        } else {
            (self.from - ms / TOOLBAR_HIDE_MS).max(0.0)
        }
    }

    /// 现在该滑出来多少（已套缓动）。
    fn shown(&self, now: Instant) -> f32 {
        let p = self.linear(now);
        1.0 - (1.0 - p).powi(3)
    }

    fn settled(&self, now: Instant) -> bool {
        let p = self.linear(now);
        if self.target { p >= 1.0 } else { p <= 0.0 }
    }

    fn retarget(&mut self, target: bool, now: Instant) {
        if target != self.target {
            self.from = self.linear(now);
            self.target = target;
            self.at = now;
        }
    }

    /// 不要动画，直接到位（比如画面断了）。
    fn jump(&mut self, target: bool) {
        self.from = if target { 1.0 } else { 0.0 };
        self.target = target;
        self.at = Instant::now();
    }
}

/// 线路带不动当前档位时建议降到哪一档：先降分辨率，已经是 720p 就降到 30 帧。
fn lower_profile(p: VideoProfile) -> Option<(VideoProfile, String)> {
    let height = match p.height {
        h if h > 1440 => Some(1440),
        h if h > 1080 => Some(1080),
        h if h > 720 => Some(720),
        _ => None,
    };
    if let Some(height) = height {
        let lower = VideoProfile { height, ..p };
        return Some((lower, lower.resolution_label().to_string()));
    }
    (p.fps > 30).then(|| (VideoProfile { fps: 30, ..p }, "30 帧".to_string()))
}

/// 降档提示在工具条上留多久；提示过一次之后这么久里不再提示（用户没理会就别一直打扰）。
const SUGGEST_SHOW: Duration = Duration::from_secs(10);
const SUGGEST_QUIET: Duration = Duration::from_secs(300);

const HID_Z: u16 = 0x1D;
const HID_F: u16 = 0x09;
const HID_Q: u16 = 0x14;

/// 窗口线程和会话线程共用的状态。
struct Shared {
    hwnd: AtomicUsize,
    /// 放视频的子窗口：铺满标题栏以下的区域，视频输出元素画在它里面。
    video_host: AtomicUsize,
    /// 鼠标正停在哪个标题栏按钮上。
    caption_hover: Mutex<Option<CaptionButton>>,
    /// 标题栏里设备名后面的灰字（档位、延迟、码率、控制状态），串流时更新。
    caption_sub: Mutex<String>,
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
    /// 测试用：解码用的显卡（`gpus::available_decoders` 里的 device），None 为默认
    decoder_device: Mutex<Option<u32>>,
    toolbar_pinned: AtomicBool,
    toolbar_visible: AtomicBool,
    /// 工具条滑入滑出的动画；`toolbar_visible` 是它要去的方向
    toolbar_anim: Mutex<ToolbarAnim>,
    /// [`ANIM_TIMER`] 开着没有
    anim_timer: AtomicBool,
    /// 线路带不动时的降档建议：(建议的档位, 按钮上的名字, 显示到什么时候)
    suggest: Mutex<Option<(VideoProfile, String, Instant)>>,
    /// 这之前不再提示降档
    suggest_quiet_until: Mutex<Option<Instant>>,
    /// 上一次 HUD 里主机是否说线路带不动（只在变成“带不动”的那一下提示）
    was_limited: AtomicBool,
    /// 状态角标的样子（[`StatsMode`]），用户在“信息”菜单里选
    stats_mode: AtomicU8,
    /// 用户换了角标样子时通知（图形界面用来按设备记住）
    #[allow(clippy::type_complexity)] // 仅此一处用到，不值得单独起类型别名
    on_stats_mode: Mutex<Option<Box<dyn Fn(StatsMode) + Send + Sync>>>,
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
    /// 工具条上次画好的内容（字和按钮），毛玻璃刷新时复用。
    toolbar_content: Mutex<Option<Content>>,
    /// 工具条上次重画时的内容摘要，没变就不重画。
    toolbar_key: Mutex<String>,
    /// 发给后台绘制线程的请求；会话窗口关掉时清空，线程随之退出。
    render_tx: Mutex<Option<std::sync::mpsc::Sender<RenderJob>>>,
    /// 后台绘制线程；窗口销毁前等它退出，免得它还在用正要销毁的窗口
    render_thread: Mutex<Option<JoinHandle<()>>>,
    /// 后台绘制线程合成好、等窗口线程贴上去的工具条 / 状态角标（只留最新的一帧）
    toolbar_frame: Mutex<Option<Composed>>,
    stats_frame: Mutex<Option<Composed>>,
    /// 状态角标上次重画的尺寸摘要和时间，限制每秒最多重画一次。
    stats_key: Mutex<(String, Option<Instant>)>,
    toolbar_hover: Mutex<Option<ToolbarItemKind>>,
    toast: Mutex<Option<(String, Instant)>>,
    copied_until: Mutex<Option<Instant>>,
    peek_until: Mutex<Option<Instant>>,
    leave_since: Mutex<Option<Instant>>,
    /// 鼠标从什么时候开始停在工具条触发带里（停够一会儿才弹出来）
    enter_since: Mutex<Option<Instant>>,
    /// 窗口关闭时的普通（非最大化、非全屏）大小，按 96 DPI 折算的逻辑像素。
    closed_size: Mutex<Option<(u32, u32)>>,
    /// 工具条收起后只在顶边显示的小把手（小把手模式开着时用）
    handle_hwnd: AtomicUsize,
    /// “只显示小把手”模式：鼠标停在顶边不弹工具条，点把手才出来
    handle_mode: AtomicBool,
    /// 把手（和工具条）的水平位置：中心在客户区宽度的哪个比例上
    handle_center: Mutex<f32>,
    handle_hover: AtomicBool,
    handle_drag: Mutex<Option<HandleDrag>>,
    /// 用户拖完把手时通知（图形界面用来记住位置）
    #[allow(clippy::type_complexity)] // 仅此一处用到，不值得单独起类型别名
    on_handle_moved: Mutex<Option<Box<dyn Fn(f32) + Send + Sync>>>,
}

/// 正在按着把手：按下时鼠标的屏幕 x、鼠标相对把手中心的偏移、是否已经拖动起来了。
struct HandleDrag {
    start_x: i32,
    grab_dx: i32,
    moved: bool,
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

    fn stats_mode(&self) -> StatsMode {
        StatsMode::from_u8(self.stats_mode.load(Ordering::Relaxed))
    }

    /// 换角标的样子：记下来（本次运行里之后的会话也用这个），摆好位置并马上重画。
    fn set_stats_mode(&self, mode: StatsMode) {
        self.stats_mode.store(mode.to_u8(), Ordering::Relaxed);
        LAST_STATS_MODE.store(mode.to_u8(), Ordering::Relaxed);
        if let Some(cb) = self.on_stats_mode.lock().unwrap().as_ref() {
            cb(mode);
        }
        // 让下一次重画不被“一秒内不重画”挡住
        self.stats_key.lock().unwrap().1 = None;
        self.sync_overlays();
        self.request_overlay_refresh();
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

    fn video_host(&self) -> HWND {
        self.video_host.load(Ordering::Relaxed) as HWND
    }

    /// 视频画面在主窗口客户区里的位置（左、上、宽、高）：标题栏以下的区域里按比例居中。
    fn video_rect(&self) -> Option<(f64, f64, f64, f64)> {
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        if unsafe { GetClientRect(self.hwnd(), &mut rc) } == 0 {
            return None;
        }
        let cap = caption_height(self.hwnd());
        rc.top += cap;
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
        Some(((cw - dw) / 2.0, f64::from(cap) + (ch - dh) / 2.0, dw, dh))
    }

    /// 把放视频的子窗口摆到标题栏以下；只在串流时显示，别的时候让进度页露出来。
    fn layout_video_host(&self, streaming: bool) {
        let (hwnd, host) = (self.hwnd(), self.video_host());
        if hwnd.is_null() || host.is_null() {
            return;
        }
        unsafe {
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let cap = caption_height(hwnd);
            // 最小化时客户区是 0×0：保持原来的大小不动。缩成 1×1 的话 d3d12videosink 调整交换链失败，
            // 报“Output window was closed”，整个会话就断了。
            let vis = if streaming { SWP_SHOWWINDOW } else { SWP_HIDEWINDOW };
            if IsIconic(hwnd) != 0 || rc.right - rc.left <= 1 || rc.bottom - rc.top - cap <= 1 {
                // 只切换显示与否（比如最小化着连接成功了），不改大小
                SetWindowPos(host, null_mut(), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | vis);
                return;
            }
            SetWindowPos(
                host,
                null_mut(),
                0,
                cap,
                (rc.right - rc.left).max(1),
                (rc.bottom - rc.top - cap).max(1),
                SWP_NOZORDER | SWP_NOACTIVATE | vis,
            );
        }
    }

    /// 重画标题栏那一条。
    fn invalidate_caption(&self) {
        let hwnd = self.hwnd();
        let cap = caption_height(hwnd);
        if cap > 0 {
            unsafe {
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                rc.bottom = cap;
                InvalidateRect(hwnd, &rc, 0);
            }
        }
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
        diag::log!("win-client: control {}", if on { "on" } else { "off" });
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

    /// 工具条要出来还是收回去：从当前位置开始动画。窗口线程以外调用时定时器开不了，
    /// 由随后的 [`Self::sync_overlays`]（在窗口线程上）补开。
    fn set_toolbar_target(&self, visible: bool) {
        self.toolbar_visible.store(visible, Ordering::Relaxed);
        self.toolbar_anim.lock().unwrap().retarget(visible, Instant::now());
        self.ensure_anim_timer();
    }

    fn toolbar_shown(&self) -> f32 {
        self.toolbar_anim.lock().unwrap().shown(Instant::now())
    }

    fn handle_hwnd(&self) -> HWND {
        self.handle_hwnd.load(Ordering::Relaxed) as HWND
    }

    fn handle_mode(&self) -> bool {
        self.handle_mode.load(Ordering::Relaxed)
    }

    /// 工具条的水平位置：小把手模式下跟着把手，否则居中。
    fn toolbar_center(&self) -> f32 {
        if self.handle_mode() { *self.handle_center.lock().unwrap() } else { 0.5 }
    }

    /// 摆好并重画小把手：小把手模式、在串流、工具条收着（或正在收回去）时显示。
    fn sync_handle(&self) {
        let visible = self.handle_mode() && self.is_streaming() && !self.toolbar_visible.load(Ordering::Relaxed);
        let center = *self.handle_center.lock().unwrap();
        if let Some((w, h)) = place_handle(self.hwnd(), self.handle_hwnd(), center, caption_height(self.hwnd()), visible) {
            present_handle(self.handle_hwnd(), w, h, overlay_scale(self), self.handle_hover.load(Ordering::Relaxed));
        }
    }

    /// 点了把手：工具条在把手的位置滑出来（鼠标离开工具条一会儿后照常收回去）。
    fn open_toolbar_from_handle(&self) {
        *self.leave_since.lock().unwrap() = None;
        // 把手随即藏起来，收不到鼠标离开的通知；下次出来时不该还是悬停的样子
        self.handle_hover.store(false, Ordering::Relaxed);
        self.toolbar_key.lock().unwrap().clear();
        self.set_toolbar_target(true);
        self.sync_overlays();
    }

    /// 动画没走完就开逐帧定时器（10 ms 一帧，实际受系统定时器精度限制）。
    fn ensure_anim_timer(&self) {
        let hwnd = self.hwnd();
        if hwnd.is_null() || self.anim_timer.load(Ordering::Relaxed) {
            return;
        }
        if self.toolbar_anim.lock().unwrap().settled(Instant::now()) {
            return;
        }
        if unsafe { SetTimer(hwnd, ANIM_TIMER, 10, None) } != 0 {
            self.anim_timer.store(true, Ordering::Relaxed);
        }
    }

    /// 主机说线路带不动当前档位：工具条滑出来提示一下，带一个“降到 1080p”的按钮。
    /// 只在刚变成“带不动”时提示，提示过 5 分钟内不再提示。
    fn suggest_lower_profile(&self, hud: &HudSnapshot) {
        let was = self.was_limited.swap(hud.bandwidth_limited, Ordering::Relaxed);
        if !hud.bandwidth_limited || was {
            return;
        }
        let now = Instant::now();
        {
            let mut quiet = self.suggest_quiet_until.lock().unwrap();
            if quiet.is_some_and(|t| now < t) {
                return;
            }
            *quiet = Some(now + SUGGEST_QUIET);
        }
        let Some((profile, label)) = lower_profile(hud.active_profile) else {
            return;
        };
        diag::log!("win-client: link cannot carry {}, suggesting {label}", hud.active_profile.display_label());
        *self.suggest.lock().unwrap() = Some((profile, label, now + SUGGEST_SHOW));
        // 工具条的显隐由窗口线程的定时器根据 peek_until 决定
        *self.peek_until.lock().unwrap() = Some(now + SUGGEST_SHOW);
    }

    fn sync_overlays(&self) {
        let streaming = self.is_streaming();
        let shown = self.toolbar_shown();
        let mode = self.stats_mode();
        self.layout_video_host(streaming);
        let video = self.video_rect().map(|(x, y, w, h)| RECT {
            left: x.round() as i32,
            top: y.round() as i32,
            right: (x + w).round() as i32,
            bottom: (y + h).round() as i32,
        });
        sync_overlay_positions(
            self.hwnd(),
            self.toolbar_hwnd(),
            self.stats_hwnd(),
            streaming,
            shown,
            self.toolbar_center(),
            mode,
            caption_height(self.hwnd()),
            video,
        );
        self.sync_handle();
        unsafe {
            if !self.hwnd().is_null() && !streaming {
                InvalidateRect(self.hwnd(), null(), 0);
            }
        }
        self.invalidate_caption();
        if streaming && shown > 0.0 {
            self.render_toolbar();
        }
        self.ensure_anim_timer();
        if streaming {
            self.render_stats();
        }
    }

    /// 请求重画顶部工具条：交给后台绘制线程，窗口线程不等。
    fn render_toolbar(&self) {
        self.queue_render(RenderJob::Toolbar);
    }

    /// 请求重画状态角标：交给后台绘制线程。
    fn render_stats(&self) {
        self.queue_render(RenderJob::Stats);
    }

    fn queue_render(&self, job: RenderJob) {
        if let Some(tx) = self.render_tx.lock().unwrap().as_ref() {
            let _ = tx.send(job);
        }
    }

    /// 重画顶部工具条（分层窗口，按 DPI 放大、抗锯齿）。在后台绘制线程上执行。
    fn render_toolbar_now(&self) {
        let tb = self.toolbar_hwnd();
        if tb.is_null() {
            return;
        }
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(tb, &mut rc) };
        let hud = self.hud.lock().unwrap().clone();
        let hover = *self.toolbar_hover.lock().unwrap();
        let toast = {
            let mut t = self.toast.lock().unwrap();
            match t.as_ref() {
                Some((text, until)) if Instant::now() < *until => Some(text.clone()),
                Some(_) => {
                    *t = None;
                    None
                }
                None => None,
            }
        };
        let suggest = {
            let mut sg = self.suggest.lock().unwrap();
            if sg.as_ref().is_some_and(|(_, _, until)| Instant::now() >= *until) {
                *sg = None;
            }
            sg.as_ref().map(|(_, label, _)| label.clone())
        };
        let info = ToolbarDrawInfo {
            device_name: &self.device_name,
            hud: hud.as_ref(),
            control: self.control.load(Ordering::Relaxed),
            audio_enabled: self.audio_enabled.load(Ordering::Relaxed),
            fullscreen: self.is_fullscreen(),
            pinned: self.toolbar_pinned.load(Ordering::Relaxed),
            hover,
            toast: toast.as_deref(),
            suggest: suggest.as_deref(),
        };
        let scale = overlay_scale(self);
        // 工具条上显示的东西没变（只是窗口挪了、统计数字变了）就不重画：
        // 重画在窗口线程上做，太频繁会让视频子窗口跟着卡
        let key = format!(
            "{}x{}@{scale}|{}{}{}{}|{:?}|{:?}|{:?}|{}",
            rc.right,
            rc.bottom,
            info.control,
            info.audio_enabled,
            info.fullscreen,
            info.pinned,
            info.hover,
            info.toast,
            info.suggest,
            hud.as_ref().map_or(String::new(), |h| format!(
                "{}/{}/{}",
                h.route_kind.label(),
                h.active_monitor,
                h.monitors.iter().map(|m| m.index.to_string()).collect::<Vec<_>>().join(",")
            )),
        );
        {
            let mut last = self.toolbar_key.lock().unwrap();
            if *last == key && self.toolbar_content.lock().unwrap().is_some() {
                return;
            }
            *last = key;
        }
        let began = Instant::now();
        if let Some((content, hits)) =
            render_content(rc.right, rc.bottom, scale, |hdc, logical| paint_toolbar(hdc, logical, &info))
        {
            *self.toolbar_hits.lock().unwrap() = hits;
            *self.toolbar_content.lock().unwrap() = Some(content);
        }
        self.refresh_toolbar_glass();
        let ms = began.elapsed().as_secs_f64() * 1000.0;
        if ms > 15.0 {
            diag::log!("win-client: toolbar repaint took {ms:.1} ms ({}x{})", rc.right, rc.bottom);
        }
    }

    /// 把画好的内容叠到半透明浅色底板上，交给窗口线程贴出去；底板后面的模糊由系统做（见 `enable_system_blur`）。
    /// 在后台绘制线程上执行。
    fn refresh_toolbar_glass(&self) {
        let frame = {
            let content = self.toolbar_content.lock().unwrap();
            let Some(content) = content.as_ref() else {
                return;
            };
            compose(
                content,
                overlay_scale(self),
                (TOOLBAR_HEIGHT / 2) as f32,
                // 几乎不透明的浅色底，不描边：圆角边缘只靠逐像素透明度抗锯齿，深色画面上不再有白边
                Backdrop::Tint { rgb: (248, 250, 253), alpha: 0.94 },
                None,
                "overlay-toolbar",
            )
        };
        if let Some(frame) = frame {
            *self.toolbar_frame.lock().unwrap() = Some(frame);
            self.post_present();
        }
    }

    /// 通知窗口线程把合成好的帧贴上去。
    fn post_present(&self) {
        let hwnd = self.hwnd();
        if !hwnd.is_null() {
            unsafe { PostMessageW(hwnd, WM_APP_PRESENT, 0, 0) };
        }
    }

    /// 把后台合成好的帧贴到工具条、状态角标上。在窗口线程上执行：
    /// 工具条动画每帧也在这个线程上改透明度，两边不会同时更新同一个窗口。
    fn apply_composed_frames(&self) {
        let toolbar = self.toolbar_frame.lock().unwrap().take();
        if let Some(frame) = toolbar {
            // 正在滑入滑出时按动画此刻的透明度贴，不然重画的那一帧会闪一下
            frame.apply(self.toolbar_hwnd(), toolbar_opacity(self.toolbar_shown()));
        }
        let stats = self.stats_frame.lock().unwrap().take();
        if let Some(frame) = stats {
            frame.apply(self.stats_hwnd(), 255);
        }
    }

    /// 停掉后台绘制线程并等它退出（窗口线程上调用，销毁浮层窗口之前）。
    ///
    /// 绘制线程只读窗口大小、合成位图、`PostMessage`，从不同步等窗口线程，所以这里等它不会死锁。
    fn stop_overlay_renderer(&self) {
        // 先关掉发送端（锁随即放开），线程处理完手上的就退出
        drop(self.render_tx.lock().unwrap().take());
        let thread = self.render_thread.lock().unwrap().take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        self.toolbar_frame.lock().unwrap().take();
        self.stats_frame.lock().unwrap().take();
    }

    /// 重画状态角标：底板几乎全透明（90% 透明），字是实的。在后台绘制线程上执行。
    fn render_stats_now(&self) {
        let st = self.stats_hwnd();
        if st.is_null() {
            return;
        }
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(st, &mut rc) };
        let hud = self.hud.lock().unwrap().clone();
        let mode = self.stats_mode();
        if mode == StatsMode::Hidden {
            return;
        }
        let scale = overlay_scale(self);
        // 数字每秒更新一次就够了；尺寸没变时，窗口挪动、统计数据到来都不在一秒内重画。
        // 重画在窗口线程上做，太频繁会让视频子窗口跟着卡。
        let key = format!("{}x{}@{scale}|{mode:?}|{}", rc.right, rc.bottom, hud.is_some());
        {
            let mut last = self.stats_key.lock().unwrap();
            if last.0 == key && last.1.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                return;
            }
            *last = (key, Some(Instant::now()));
        }
        let began = Instant::now();
        if let Some((content, ())) =
            render_content(rc.right, rc.bottom, scale, |hdc, logical| paint_stats_badge(hdc, logical, hud.as_ref(), mode))
            // 80% 透明的黑底，不画边框
            && let Some(frame) =
                compose(&content, scale, 12.0, Backdrop::Tint { rgb: (0, 0, 0), alpha: 0.2 }, None, "overlay-stats")
        {
            *self.stats_frame.lock().unwrap() = Some(frame);
            self.post_present();
        }
        let ms = began.elapsed().as_secs_f64() * 1000.0;
        if ms > 15.0 {
            diag::log!("win-client: status badge repaint took {ms:.1} ms ({}x{})", rc.right, rc.bottom);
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

/// 浮层重画请求。
#[derive(Clone, Copy)]
enum RenderJob {
    Toolbar,
    Stats,
}

/// 浮层的后台绘制线程：超采样画字、合成透明度都比较费时（十几到几十毫秒），
/// 放在窗口线程上会拖住窗口，视频子窗口也跟着卡。这里攒一批请求只做最后一次。
///
/// 线程只合成位图，贴到窗口上（`UpdateLayeredWindow`）由窗口线程做（见 [`WM_APP_PRESENT`]）。
/// 发送端丢掉后线程退出；返回的句柄由窗口线程在销毁浮层窗口前 join。
fn spawn_overlay_renderer(shared: Arc<Shared>) -> (std::sync::mpsc::Sender<RenderJob>, Option<JoinHandle<()>>) {
    let (tx, rx) = std::sync::mpsc::channel::<RenderJob>();
    let thread = std::thread::Builder::new().name("ggyc-overlay-render".into()).spawn(move || {
        while let Ok(first) = rx.recv() {
            let (mut toolbar, mut stats) = (false, false);
            for job in std::iter::once(first).chain(rx.try_iter()) {
                match job {
                    RenderJob::Toolbar => toolbar = true,
                    RenderJob::Stats => stats = true,
                }
            }
            if toolbar {
                shared.render_toolbar_now();
            }
            if stats {
                shared.render_stats_now();
            }
        }
    });
    let thread = thread.map_err(|err| diag::warn!("win-client: cannot start overlay render thread: {err}")).ok();
    (tx, thread)
}

/// 浮层按主窗口的 DPI 放大。
fn overlay_scale(shared: &Shared) -> f32 {
    window_scale(shared.hwnd())
}

/// 浮层窗口收到的鼠标坐标（物理像素）换算成绘制用的逻辑像素。
fn overlay_point(shared: &Shared, lparam: LPARAM) -> (i32, i32) {
    let scale = overlay_scale(shared);
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    ((x as f32 / scale) as i32, (y as f32 / scale) as i32)
}

/// 客户区坐标（来自鼠标消息的 lparam）是否落在自绘标题栏上。按住鼠标拖动画面时不算（那是在操作远端）。
fn in_caption(hwnd: HWND, lparam: LPARAM) -> bool {
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    y >= 0 && y < caption_height(hwnd) && unsafe { GetCapture() } != hwnd
}

/// 鼠标当前是否停在自绘标题栏上。
fn cursor_in_caption(hwnd: HWND) -> bool {
    unsafe {
        let mut pt: POINT = std::mem::zeroed();
        if GetCursorPos(&mut pt) == 0 {
            return false;
        }
        ScreenToClient(hwnd, &mut pt);
        pt.y >= 0 && pt.y < caption_height(hwnd)
    }
}

/// 改窗口大小用的边框厚度（随 DPI 变化）。
fn resize_border(hwnd: HWND) -> i32 {
    use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96);
        GetSystemMetricsForDpi(SM_CYFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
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
        WM_MOUSEMOVE => {
            let (x, y) = overlay_point(&shared, lparam);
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
                shared.render_toolbar();
            }
            return 0;
        }
        WM_LBUTTONUP => {
            let (x, y) = overlay_point(&shared, lparam);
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
                        let k = overlay_scale(&shared);
                        let mut pt = POINT { x: (hit.rect.left as f32 * k) as i32, y: (hit.rect.bottom as f32 * k) as i32 };
                        unsafe { ClientToScreen(hwnd, &mut pt) };
                        shared.menu_open.store(true, Ordering::Relaxed);
                        let hud = shared.hud.lock().unwrap().clone();
                        let decoder = *shared.decoder_device.lock().unwrap();
                        let choice = show_quality_menu(shared.hwnd(), pt, hud.as_ref(), decoder);
                        shared.menu_open.store(false, Ordering::Relaxed);
                        match choice {
                            Some(QualityChoice::Action(act)) => shared.push_action(act),
                            // 解码管线在下一帧到来时按新显卡重建（等关键帧）
                            Some(QualityChoice::Decoder(device)) => *shared.decoder_device.lock().unwrap() = device,
                            None => {}
                        }
                    }
                    ToolbarItemKind::Stats => {
                        let k = overlay_scale(&shared);
                        let mut pt = POINT { x: (hit.rect.left as f32 * k) as i32, y: (hit.rect.bottom as f32 * k) as i32 };
                        unsafe { ClientToScreen(hwnd, &mut pt) };
                        shared.menu_open.store(true, Ordering::Relaxed);
                        let choice = show_stats_menu(shared.hwnd(), pt, shared.stats_mode());
                        shared.menu_open.store(false, Ordering::Relaxed);
                        if let Some(mode) = choice {
                            diag::log!("win-client: stats badge {mode:?}");
                            shared.set_stats_mode(mode);
                        }
                    }
                    ToolbarItemKind::SpecialKeys => {
                        let k = overlay_scale(&shared);
                        let mut pt = POINT { x: (hit.rect.left as f32 * k) as i32, y: (hit.rect.bottom as f32 * k) as i32 };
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
                        shared.render_toolbar();
                    }
                    ToolbarItemKind::Fullscreen => {
                        shared.toggle_fullscreen();
                    }
                    ToolbarItemKind::Pin => {
                        let next = !shared.toolbar_pinned.load(Ordering::Relaxed);
                        shared.toolbar_pinned.store(next, Ordering::Relaxed);
                        shared.render_toolbar();
                    }
                    ToolbarItemKind::LowerResolution => {
                        let picked = shared.suggest.lock().unwrap().take();
                        if let Some((profile, label, _)) = picked {
                            diag::log!("win-client: lowering to {label} as suggested");
                            shared.push_action(UiAction::SetProfile(profile));
                        }
                        *shared.peek_until.lock().unwrap() = None;
                        shared.render_toolbar();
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

/// 小把手：点一下工具条滑出来；按住左右拖可以挪到顶边任意位置（工具条随后也在那里出来）。
unsafe extern "system" fn handle_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(shared) = current() else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        WM_LBUTTONDOWN => {
            let mut pt: POINT = unsafe { std::mem::zeroed() };
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe {
                GetCursorPos(&mut pt);
                GetWindowRect(hwnd, &mut rc);
                SetCapture(hwnd);
            }
            *shared.handle_drag.lock().unwrap() =
                Some(HandleDrag { start_x: pt.x, grab_dx: pt.x - (rc.left + rc.right) / 2, moved: false });
            return 0;
        }
        WM_MOUSEMOVE => {
            if !shared.handle_hover.swap(true, Ordering::Relaxed) {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe { TrackMouseEvent(&mut tme) };
                shared.sync_handle();
            }
            if unsafe { GetCapture() } != hwnd {
                return 0;
            }
            let mut pt: POINT = unsafe { std::mem::zeroed() };
            unsafe { GetCursorPos(&mut pt) };
            let main = shared.hwnd();
            let scale = overlay_scale(&shared);
            let center = {
                let mut drag = shared.handle_drag.lock().unwrap();
                let Some(d) = drag.as_mut() else { return 0 };
                // 挪动超过几个像素才算拖，手抖一下还是点击
                if !d.moved && (pt.x - d.start_x).abs() < (4.0 * scale).round() as i32 {
                    return 0;
                }
                d.moved = true;
                let mut tl = POINT { x: 0, y: 0 };
                let mut crc: RECT = unsafe { std::mem::zeroed() };
                unsafe {
                    ClientToScreen(main, &mut tl);
                    GetClientRect(main, &mut crc);
                }
                let cw = (crc.right - crc.left).max(1);
                let hw = (HANDLE_W as f32 * scale).round() as i32;
                // 存的是把手实际所在的位置（拖出窗口两边时贴边）
                let left = handle_left(cw, hw, (pt.x - d.grab_dx - tl.x) as f32 / cw as f32);
                (left + hw / 2) as f32 / cw as f32
            };
            *shared.handle_center.lock().unwrap() = center;
            shared.sync_handle();
            return 0;
        }
        WM_LBUTTONUP => {
            let drag = shared.handle_drag.lock().unwrap().take();
            unsafe { ReleaseCapture() };
            match drag {
                Some(d) if d.moved => {
                    let center = *shared.handle_center.lock().unwrap();
                    diag::log!("win-client: toolbar handle moved to {center:.3}");
                    if let Some(cb) = shared.on_handle_moved.lock().unwrap().as_ref() {
                        cb(center);
                    }
                }
                Some(_) => shared.open_toolbar_from_handle(),
                None => {}
            }
            return 0;
        }
        WM_CAPTURECHANGED => {
            // 拖到一半被别的窗口抢走了鼠标：停在哪就记哪
            let drag = shared.handle_drag.lock().unwrap().take();
            if drag.is_some_and(|d| d.moved)
                && let Some(cb) = shared.on_handle_moved.lock().unwrap().as_ref()
            {
                cb(*shared.handle_center.lock().unwrap());
            }
            return 0;
        }
        WM_MOUSELEAVE => {
            if shared.handle_hover.swap(false, Ordering::Relaxed) {
                shared.sync_handle();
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
        WM_LBUTTONUP => {
            // 角标一般不接鼠标；能点到时在详细和精简之间切换
            let next = match shared.stats_mode() {
                StatsMode::Detailed => StatsMode::Compact,
                _ => StatsMode::Detailed,
            };
            shared.set_stats_mode(next);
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
    // 鼠标离开标题栏按钮进到画面里：取消按钮的悬停高亮
    if msg == WM_MOUSEMOVE && !in_caption(hwnd, lparam) && shared.caption_hover.lock().unwrap().take().is_some() {
        shared.invalidate_caption();
    }
    match msg {
        // ── 自绘标题栏 ──
        WM_NCCALCSIZE if wparam != 0 && caption_height(hwnd) > 0 => {
            // 去掉系统标题栏：左、右、下边框照旧（保留拖边改大小、贴靠），顶上由自绘标题栏代替。
            // 最大化时窗口会超出屏幕一圈边框，顶上要让出这一截，否则标题栏被切掉。
            let params = unsafe { &mut *(lparam as *mut NCCALCSIZE_PARAMS) };
            let top = params.rgrc[0].top;
            let result = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            let params = unsafe { &mut *(lparam as *mut NCCALCSIZE_PARAMS) };
            params.rgrc[0].top = top + if unsafe { IsZoomed(hwnd) } != 0 { resize_border(hwnd) } else { 0 };
            return result;
        }
        WM_NCHITTEST if caption_height(hwnd) > 0 => {
            let hit = unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            if hit != HTCLIENT as LRESULT {
                return hit;
            }
            let mut pt = POINT {
                x: (lparam & 0xFFFF) as u16 as i16 as i32,
                y: ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32,
            };
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe {
                ScreenToClient(hwnd, &mut pt);
                GetClientRect(hwnd, &mut rc);
            }
            let cap = caption_height(hwnd);
            let border = resize_border(hwnd);
            // 顶边没有系统边框了，自己留出改大小的那一条
            if unsafe { IsZoomed(hwnd) } == 0 && pt.y < border {
                return if pt.x < border * 2 {
                    HTTOPLEFT
                } else if pt.x >= rc.right - border * 2 {
                    HTTOPRIGHT
                } else {
                    HTTOP
                } as LRESULT;
            }
            if pt.y < cap {
                let on_button = caption_buttons(rc.right, cap, window_scale(hwnd))
                    .iter()
                    .any(|(_, r)| pt_in_rect(r, pt.x, pt.y));
                // 按钮自己处理点击；其余地方当作标题栏：拖动、双击最大化、右键系统菜单
                return if on_button { HTCLIENT } else { HTCAPTION } as LRESULT;
            }
            return HTCLIENT as LRESULT;
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK if in_caption(hwnd, lparam) => {
            let (x, y) = ((lparam & 0xFFFF) as u16 as i16 as i32, ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32);
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe { GetClientRect(hwnd, &mut rc) };
            let hit = caption_buttons(rc.right, caption_height(hwnd), window_scale(hwnd))
                .into_iter()
                .find(|(_, r)| pt_in_rect(r, x, y))
                .map(|(kind, _)| kind);
            match msg {
                WM_MOUSEMOVE => {
                    let mut hover = shared.caption_hover.lock().unwrap();
                    if *hover != hit {
                        *hover = hit;
                        drop(hover);
                        shared.invalidate_caption();
                        // 鼠标直接移出窗口时也要收到通知，好取消高亮
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        unsafe { TrackMouseEvent(&mut tme) };
                    }
                }
                WM_LBUTTONUP => match hit {
                    Some(CaptionButton::Minimize) => unsafe {
                        ShowWindow(hwnd, SW_MINIMIZE);
                    },
                    Some(CaptionButton::Maximize) => unsafe {
                        ShowWindow(hwnd, if IsZoomed(hwnd) != 0 { SW_RESTORE } else { SW_MAXIMIZE });
                    },
                    Some(CaptionButton::Close) => unsafe {
                        PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    },
                    None => {}
                },
                _ => {}
            }
            return 0;
        }
        WM_MOUSELEAVE => {
            if shared.caption_hover.lock().unwrap().take().is_some() {
                shared.invalidate_caption();
            }
            return 0;
        }
        WM_SETCURSOR if (lparam & 0xFFFF) as u32 == HTCLIENT && cursor_in_caption(hwnd) => {
            unsafe { SetCursor(LoadCursorW(null_mut(), IDC_ARROW)) };
            return 1;
        }
        WM_CLOSE => {
            shared.push_action(UiAction::Quit);
            shared.push_window_event(SessionWindowEvent::CancelOrClose);
            return 0;
        }
        WM_APP_QUIT => {
            *shared.closed_size.lock().unwrap() = unsafe { normal_logical_size(hwnd, &shared) };
            // 先停掉后台绘制线程（关通道并等它退出），再销毁它会用到的浮层窗口
            shared.stop_overlay_renderer();
            let tb = shared.toolbar_hwnd.swap(0, Ordering::Relaxed) as HWND;
            let st = shared.stats_hwnd.swap(0, Ordering::Relaxed) as HWND;
            let hd = shared.handle_hwnd.swap(0, Ordering::Relaxed) as HWND;
            unsafe {
                if !hd.is_null() {
                    DestroyWindow(hd);
                }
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
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe { GetClientRect(hwnd, &mut rc) };
            let cap = caption_height(hwnd);
            if cap > 0 {
                // 没在串流时（连接中、失败页）不显示上一次的统计
                let sub = if streaming { shared.caption_sub.lock().unwrap().clone() } else { String::new() };
                let hover = *shared.caption_hover.lock().unwrap();
                let maximized = unsafe { IsZoomed(hwnd) } != 0;
                paint_caption(hdc, rc.right, cap, window_scale(hwnd), &shared.device_name, &sub, maximized, hover);
            }
            // 串流时标题栏以下是视频子窗口，不用画
            if !streaming {
                rc.top += cap;
                let stage = shared.stage.lock().unwrap().clone();
                let hover = *shared.main_hover.lock().unwrap();
                let copied = shared
                    .copied_until
                    .lock()
                    .unwrap()
                    .is_some_and(|u| Instant::now() < u);
                let hits = paint_stage_screen(hdc, rc, window_scale(hwnd), &shared.device_name, &stage, hover, copied);
                *shared.main_hits.lock().unwrap() = hits;
            }
            unsafe { EndPaint(hwnd, &ps) };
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
        WM_TIMER if wparam == ANIM_TIMER => {
            let now = Instant::now();
            let (shown, settled) = {
                let anim = shared.toolbar_anim.lock().unwrap();
                (anim.shown(now), anim.settled(now))
            };
            if streaming {
                place_toolbar(hwnd, shared.toolbar_hwnd(), shown, shared.toolbar_center(), caption_height(hwnd));
            }
            if settled {
                unsafe { KillTimer(hwnd, ANIM_TIMER) };
                shared.anim_timer.store(false, Ordering::Relaxed);
            }
            return 0;
        }
        WM_TIMER if wparam == OVERLAY_TIMER => {
            if streaming {
                let pinned = shared.toolbar_pinned.load(Ordering::Relaxed);
                let menu_open = shared.menu_open.load(Ordering::Relaxed);
                let cur_vis = shared.toolbar_visible.load(Ordering::Relaxed);
                let (handle_mode, center) = (shared.handle_mode(), shared.toolbar_center());
                let mut peek = shared.peek_until.lock().unwrap();
                let mut leave = shared.leave_since.lock().unwrap();
                let mut enter = shared.enter_since.lock().unwrap();
                let next_vis = update_toolbar_auto_visibility(
                    hwnd, pinned, menu_open, handle_mode, center, &mut peek, &mut leave, &mut enter, cur_vis,
                );
                drop(peek);
                drop(leave);
                drop(enter);
                if next_vis != cur_vis {
                    shared.set_toolbar_target(next_vis);
                    if next_vis {
                        // 工具条每次出现都重画一次，别指望隐藏前贴上去的图还在
                        shared.toolbar_key.lock().unwrap().clear();
                    }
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
        WM_APP_HOTKEY => {
            match wparam {
                HOTKEY_CONTROL => shared.set_control(!shared.control.load(Ordering::Relaxed)),
                HOTKEY_FULLSCREEN => shared.toggle_fullscreen(),
                HOTKEY_QUIT => {
                    shared.push_action(UiAction::Quit);
                    shared.push_window_event(SessionWindowEvent::CancelOrClose);
                }
                _ => {}
            }
            return 0;
        }
        WM_APP_REFRESH_OVERLAYS => {
            shared.sync_overlays();
            return 0;
        }
        WM_APP_PRESENT => {
            shared.apply_composed_frames();
            return 0;
        }
        WM_APP_CURSOR => {
            shared.rebuild_cursor();
            return 0;
        }
        WM_APP_TITLE => {
            let title = wide(&shared.title.lock().unwrap());
            unsafe { SetWindowTextW(hwnd, title.as_ptr()) };
            shared.invalidate_caption();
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
                // 进度页的按钮位置是相对标题栏下沿算的
                // 进度页按钮的位置是逻辑像素、相对标题栏下沿
                let k = window_scale(hwnd);
                let x = ((lparam & 0xFFFF) as u16 as i16 as f32 / k) as i32;
                let y = ((((lparam >> 16) & 0xFFFF) as u16 as i16 as i32 - caption_height(hwnd)) as f32 / k) as i32;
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
                // 进度页按钮的位置是逻辑像素、相对标题栏下沿
                let k = window_scale(hwnd);
                let x = ((lparam & 0xFFFF) as u16 as i16 as f32 / k) as i32;
                let y = ((((lparam >> 16) & 0xFFFF) as u16 as i16 as i32 - caption_height(hwnd)) as f32 / k) as i32;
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
            // 钩子在单独的线程里，动窗口的事交给界面线程做，钩子本身不能等
            let which = match hid {
                HID_Z => HOTKEY_CONTROL,
                HID_F => HOTKEY_FULLSCREEN,
                _ => HOTKEY_QUIT,
            };
            unsafe { PostMessageW(shared.hwnd(), WM_APP_HOTKEY, which, 0) };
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

/// 在单独的线程上装低级键盘钩子，这个线程除了跑钩子什么都不做。
///
/// 系统规定钩子必须在约 1 秒内返回，超时就会悄悄把钩子摘掉，而且不通知。以前钩子装在界面线程上，
/// 界面线程偶尔卡一下（比如摆放视频子窗口时等解码线程），键盘就再也转发不过去了，只能重连。
/// 返回钩子线程的 ID（结束时给它发 `WM_QUIT`）和线程句柄。
fn spawn_keyboard_hook() -> Option<(u32, std::thread::JoinHandle<()>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("ggyc-keyboard-hook".into())
        .spawn(move || unsafe {
            let hinstance = GetModuleHandleW(null());
            let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), hinstance, 0);
            if hook.is_null() {
                diag::warn!("win-client: keyboard hook install failed, keys will not be forwarded to host");
                let _ = tx.send(None);
                return;
            }
            let _ = tx.send(Some(windows_sys::Win32::System::Threading::GetCurrentThreadId()));
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            UnhookWindowsHookEx(hook);
        })
        .ok()?;
    match rx.recv() {
        Ok(Some(tid)) => Some((tid, thread)),
        _ => {
            let _ = thread.join();
            None
        }
    }
}

/// 窗口的普通大小（最大化、全屏时取还原后的大小），按 96 DPI 折算成逻辑像素。
unsafe fn normal_logical_size(hwnd: HWND, shared: &Shared) -> Option<(u32, u32)> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowPlacement, WINDOWPLACEMENT};
    unsafe {
        let rc = if let Some((_, rc)) = *shared.windowed.lock().unwrap() {
            rc
        } else {
            let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
            wp.length = size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(hwnd, &mut wp) == 0 {
                return None;
            }
            wp.rcNormalPosition
        };
        let scale = window_scale(hwnd);
        let w = ((rc.right - rc.left) as f32 / scale).round();
        let h = ((rc.bottom - rc.top) as f32 / scale).round();
        (w >= 200.0 && h >= 150.0).then_some((w as u32, h as u32))
    }
}

/// 按上次的大小把窗口摆到鼠标所在屏幕的可用区域（不含任务栏）正中间。
/// 大小是逻辑像素，按那块屏幕的 DPI 放大；比可用区域宽或高时收到可用区域的宽或高。
unsafe fn place_centered(hwnd: HWND, logical: (u32, u32)) {
    use windows_sys::Win32::Graphics::Gdi::MonitorFromPoint;
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    unsafe {
        let mut pt: POINT = std::mem::zeroed();
        GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut mi) == 0 {
            return;
        }
        let (mut dx, mut dy) = (96u32, 96u32);
        if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) != 0 || dx == 0 {
            dx = 96;
        }
        let scale = dx as f32 / 96.0;
        let work = mi.rcWork;
        let (ww, wh) = (work.right - work.left, work.bottom - work.top);
        let w = ((logical.0 as f32 * scale).round() as i32).min(ww);
        let h = ((logical.1 as f32 * scale).round() as i32).min(wh);
        let x = work.left + (ww - w) / 2;
        let y = work.top + (wh - h) / 2;
        SetWindowPos(hwnd, null_mut(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

fn ui_thread(
    shared: Arc<Shared>,
    title: String,
    initial_size: Option<(u32, u32)>,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) {
    unsafe {
        let hinstance = GetModuleHandleW(null());
        let main_cls = wide("GgycClientWindow");
        let vh_cls = wide("GgycVideoHost");
        let tb_cls = wide("GgycToolbarOverlay");
        let st_cls = wide("GgycStatsOverlay");
        let hd_cls = wide("GgycToolbarHandle");

        #[allow(clippy::manual_dangling_ptr)] // 这里是 MAKEINTRESOURCE(1)：资源 ID 1，不是悬垂指针，不能换成 dangling()
        let big_icon = LoadImageW(
            hinstance,
            1 as *const u16,
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        ) as HICON;
        #[allow(clippy::manual_dangling_ptr)] // 这里是 MAKEINTRESOURCE(1)：资源 ID 1，不是悬垂指针，不能换成 dangling()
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
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: hinstance,
            hbrBackground: GetStockObject(BLACK_BRUSH),
            lpszClassName: vh_cls.as_ptr(),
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
            lpfnWndProc: Some(handle_proc),
            hInstance: hinstance,
            hCursor: LoadCursorW(null_mut(), IDC_HAND),
            lpszClassName: hd_cls.as_ptr(),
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
        // 让 WM_NCCALCSIZE 立即生效：系统标题栏换成自绘的
        SetWindowPos(hwnd, null_mut(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);
        if let Some(size) = initial_size {
            place_centered(hwnd, size);
        }

        // 放视频的子窗口：禁用状态，鼠标消息直接落到主窗口（主窗口负责转发给远端）。
        // 一开始就按主窗口客户区的大小建：窗口以最小化状态打开时，摆放会被跳过（见 layout_video_host），
        // 1×1 的子窗口会让 d3d12videosink 报“Output window was closed”。
        let mut crc: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut crc);
        let video_host = CreateWindowExW(
            0,
            vh_cls.as_ptr(),
            null(),
            WS_CHILD | WS_DISABLED | WS_CLIPCHILDREN,
            0,
            0,
            (crc.right - crc.left).max(640),
            (crc.bottom - crc.top).max(360),
            hwnd,
            null_mut(),
            hinstance,
            null(),
        );
        shared.video_host.store(video_host as usize, Ordering::Relaxed);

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
            // 不开系统模糊：模糊只能按窗口区域（没有抗锯齿的圆角）裁，胶囊边上会出现锯齿毛边
            shared.toolbar_hwnd.store(tb_hwnd as usize, Ordering::Relaxed);
        }

        // 状态角标不挡鼠标：点击直接穿过去落到画面上
        let st_hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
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
            shared.stats_hwnd.store(st_hwnd as usize, Ordering::Relaxed);
        }

        let hd_hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            hd_cls.as_ptr(),
            wide("GGYC Toolbar Handle").as_ptr(),
            WS_POPUP,
            0,
            0,
            40,
            20,
            hwnd,
            null_mut(),
            hinstance,
            null(),
        );
        if !hd_hwnd.is_null() {
            shared.handle_hwnd.store(hd_hwnd as usize, Ordering::Relaxed);
        }

        let (render_tx, render_thread) = spawn_overlay_renderer(shared.clone());
        *shared.render_tx.lock().unwrap() = Some(render_tx);
        *shared.render_thread.lock().unwrap() = render_thread;
        let hook = spawn_keyboard_hook();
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
        if let Some((tid, thread)) = hook {
            PostThreadMessageW(tid, WM_QUIT, 0, 0);
            let _ = thread.join();
        }
        // 正常情况下 WM_APP_QUIT 已经停掉了后台绘制线程；窗口被别的方式销毁时在这里补上
        shared.stop_overlay_renderer();
        UnregisterClassW(main_cls.as_ptr(), hinstance);
        UnregisterClassW(vh_cls.as_ptr(), hinstance);
        UnregisterClassW(tb_cls.as_ptr(), hinstance);
        UnregisterClassW(st_cls.as_ptr(), hinstance);
        UnregisterClassW(hd_cls.as_ptr(), hinstance);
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
    /// `initial_size`：上次关闭时的窗口大小（逻辑像素，来自 [`Self::closed_size`]）。
    /// 有就按这个大小在鼠标所在屏幕居中打开；没有就用默认大小和系统默认位置。
    pub fn open(
        device_name: &str,
        control: bool,
        audio_enabled: bool,
        initial_stage: SessionStage,
        initial_size: Option<(u32, u32)>,
    ) -> Result<Self> {
        let mut scan_to_hid = HashMap::new();
        for hid in 0x04u16..=0xE7 {
            if let Some(key) = hid_to_win_scancode(hid) {
                scan_to_hid.entry(key).or_insert(hid);
            }
        }
        let title = format!("GG远程 — {device_name}");
        let shared = Arc::new(Shared {
            hwnd: AtomicUsize::new(0),
            video_host: AtomicUsize::new(0),
            caption_hover: Mutex::new(None),
            caption_sub: Mutex::new(String::new()),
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
            // 测试用：环境变量 GGYC_DECODER_DEVICE 指定一开始用第几块显卡解码（菜单里也能换）
            decoder_device: Mutex::new(std::env::var("GGYC_DECODER_DEVICE").ok().and_then(|v| v.trim().parse().ok())),
            toolbar_pinned: AtomicBool::new(false),
            toolbar_visible: AtomicBool::new(false),
            toolbar_anim: Mutex::new(ToolbarAnim::new()),
            anim_timer: AtomicBool::new(false),
            suggest: Mutex::new(None),
            suggest_quiet_until: Mutex::new(None),
            was_limited: AtomicBool::new(false),
            // 状态角标默认展开，显示全部统计
            stats_mode: AtomicU8::new(initial_stats_mode().to_u8()),
            on_stats_mode: Mutex::new(None),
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
            toolbar_content: Mutex::new(None),
            toolbar_key: Mutex::new(String::new()),
            render_tx: Mutex::new(None),
            render_thread: Mutex::new(None),
            toolbar_frame: Mutex::new(None),
            stats_frame: Mutex::new(None),
            stats_key: Mutex::new((String::new(), None)),
            toolbar_hover: Mutex::new(None),
            toast: Mutex::new(None),
            copied_until: Mutex::new(None),
            peek_until: Mutex::new(None),
            leave_since: Mutex::new(None),
            enter_since: Mutex::new(None),
            closed_size: Mutex::new(None),
            handle_hwnd: AtomicUsize::new(0),
            handle_mode: AtomicBool::new(false),
            handle_center: Mutex::new(0.5),
            handle_hover: AtomicBool::new(false),
            handle_drag: Mutex::new(None),
            on_handle_moved: Mutex::new(None),
        });
        *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(shared.clone());

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (thread_shared, thread_title) = (shared.clone(), title);
        let ui = std::thread::Builder::new()
            .name("ggyc-win-ui".into())
            .spawn(move || ui_thread(thread_shared, thread_title, initial_size, ready_tx))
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
        if becoming_streaming && !self.shared.handle_mode() {
            // 刚出画面时把顶部工具条轻展 2.5 秒提示位置，随后自动收起（小把手模式下把手一直在，不用提示）
            *self.shared.peek_until.lock().unwrap() = Some(Instant::now() + Duration::from_millis(2500));
            self.shared.set_toolbar_target(true);
        } else if !becoming_streaming {
            self.shared.release_all();
            self.shared.toolbar_visible.store(false, Ordering::Relaxed);
            self.shared.toolbar_anim.lock().unwrap().jump(false);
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

    /// 对方主动结束了会话：显示原因，只能关闭。
    pub fn set_ended(&self, reason: impl Into<String>) {
        self.set_stage(SessionStage::Ended { reason: reason.into() });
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
            chosen_decoder_reset_at: None,
            input_rx: Some(input_rx),
            audio: None,
            audio_failed: false,
            title_at: None,
            finished: false,
            pacer: None,
            pacer_inflight: Arc::new(AtomicUsize::new(0)),
            playout_delay: None,
            audio_offset_ms: 0,
        };
        sink.chain = Some(sink.build_chain(Codec::H264, None)?);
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

    /// 这台设备记住的角标样子（会话开始前调用，不触发通知）。
    ///
    /// 调用方在 Tokio 线程上：摆放浮层（`ShowWindow`、`SetWindowPos`…）只能在窗口线程上做，
    /// 这里只记下样子，再投递消息让窗口线程去摆、去重画。
    pub fn set_initial_stats_mode(&self, mode: StatsMode) {
        self.shared.stats_mode.store(mode.to_u8(), Ordering::Relaxed);
        self.shared.request_overlay_refresh();
    }

    /// 用户在会话里换角标样子时调用 `f`。
    pub fn on_stats_mode_changed(&self, f: impl Fn(StatsMode) + Send + Sync + 'static) {
        *self.shared.on_stats_mode.lock().unwrap() = Some(Box::new(f));
    }

    /// 顶部工具条用“小把手”模式：平时只在顶边 `center`（客户区宽度的比例，None 为正中）处显示一个
    /// 带向下箭头的半圆，点了才出来。会话开始前调用。
    pub fn set_toolbar_handle(&self, enabled: bool, center: Option<f32>) {
        self.shared.handle_mode.store(enabled, Ordering::Relaxed);
        *self.shared.handle_center.lock().unwrap() = center.filter(|c| c.is_finite()).unwrap_or(0.5).clamp(0.0, 1.0);
        self.shared.request_overlay_refresh();
    }

    /// 用户拖完小把手时调用 `f`（参数是新的水平位置，同 [`Self::set_toolbar_handle`]）。在窗口线程上调用。
    pub fn on_toolbar_handle_moved(&self, f: impl Fn(f32) + Send + Sync + 'static) {
        *self.shared.on_handle_moved.lock().unwrap() = Some(Box::new(f));
    }

    /// 窗口关闭（[`Self::close`]）后它最后的普通大小，逻辑像素；还没关或取不到时为 `None`。
    pub fn closed_size(&self) -> Option<(u32, u32)> {
        *self.shared.closed_size.lock().unwrap()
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
        // 解码和拷出之间隔一个小队列，两步各占一个线程、可以重叠：同一个线程里先等这一帧解完、再拷出来，
        // 核显上每帧合计超过 11 ms，跟不上 90 帧（2026-12-09 实测 2K 90 帧只能解 77 帧，积压后反复清空、画面闪）
        D3D12.get_or_init(|| {
            format!(
                "queue max-size-buffers=2 max-size-bytes=0 max-size-time=0 ! d3d11download ! video/x-raw ! {QUEUE} ! \
                 d3d12videosink name=vsink sync=false"
            )
        })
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
    /// 解码用的显卡（None 为默认那块）
    decoder_device: Option<u32>,
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
}

impl Drop for Chain {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// 控制端的声音播放：一个会自己调深浅的小抖动缓冲，Opus 解码后交给 WASAPI。
///
/// 每个包按序号打时间戳（不是按到达时间）：定好起点后，第 n 个包在“起点 + n 帧”播放，
/// 起点比定起点那一刻晚 `target`，用来吸收网络抖动。播放按声卡自己的时钟走。
/// - 序号跳了说明真丢了包，时间戳里留出空当，由解码器的丢包补偿（PLC）补上。
/// - 包来得太晚（抖动超过缓冲，或者对方时钟比声卡慢）：以这个包重新定起点，断一下，缓冲加深一档。
/// - 积压比目标多（对方时钟比声卡快，或者缓冲刚变浅）：丢掉一个包，后面的时间戳整体前移一帧，不留空当。
/// - 一段时间没有来晚的包，缓冲变浅一档。网络稳的时候保持在最浅。
///
/// 管线延迟设成 0：声卡输出本身的延迟不计入同步，否则 GStreamer 会在缓冲之外再推迟约 20 ms。
///
/// 2026-12-09 之前是按到达时间打时间戳（`do-timestamp`）且不同步播放：网络一抖，解码器就以为丢了包，
/// 插进补偿出来的声音，晚到的包又照样播放，听起来有“锯齿感、机械感”。实测 10 ms 的随机抖动下
/// 约 7%–39% 的 10 ms 片段不干净；改成现在这样后只剩开头结尾各一段。
struct AudioPlayback {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    jitter: AudioJitter,
}

/// 抖动缓冲的排期部分（不碰 GStreamer，可以单独测试）：决定每个包丢掉还是在什么时刻播放。
struct AudioJitter {
    target: Duration,
    /// 缓冲最浅到多少：画面有播放缓冲时（均衡、流畅模式）声音攒同样多，不然声音比画面早；
    /// 再加上用户设的声音延后量
    floor: Duration,
    /// 画面的播放缓冲（均衡、流畅模式）
    video_delay: Option<Duration>,
    /// 用户设的声音延后量（声音偏移为正时）
    extra: Duration,
    /// (起点序号, 起点时间戳)
    base: Option<(u32, gst::ClockTime)>,
    /// 最后推进去（或主动丢掉）的包相对起点的帧序号
    last_index: Option<i64>,
    discont: bool,
    /// 最近一次来晚的时刻；隔够 [`AUDIO_TARGET_DECAY_AFTER`] 才让缓冲变浅
    last_late: Instant,
    stats: AudioJitterStats,
}

/// 抖动缓冲的调整次数。
#[derive(Debug, Default, Clone, Copy)]
struct AudioJitterStats {
    pushed: u64,
    rebased_late: u64,
    dropped_backlog: u64,
    dropped_old: u64,
    /// 序号乱跳（大幅往前或往回）后重新定起点的次数
    resynced: u64,
    max_target_ms: u64,
}

/// 缓冲最浅（也是一开始）的深度。
const AUDIO_TARGET_MIN: Duration = Duration::from_millis(20);
/// 缓冲最深的深度。
const AUDIO_TARGET_MAX: Duration = Duration::from_millis(100);
/// 跟着画面的播放缓冲，声音缓冲最多攒这么深。
const AUDIO_FLOOR_MAX: Duration = Duration::from_millis(160);
/// 每次来晚加深这么多。
const AUDIO_TARGET_STEP_UP: Duration = Duration::from_millis(10);
/// 每次变浅这么多。
const AUDIO_TARGET_STEP_DOWN: Duration = Duration::from_millis(5);
/// 这么久没有来晚的包，缓冲变浅一档。
const AUDIO_TARGET_DECAY_AFTER: Duration = Duration::from_secs(15);
/// 包离播放时刻不足这么多就当作来晚了：声卡按 10 ms 一块提前取数据，再晚就赶不上，
/// 会被截掉一截（实测 8 ms 时 10 ms 抖动下就有约 1 成片段不干净）。
const AUDIO_MIN_LEAD: Duration = Duration::from_millis(15);
/// 积压超过“目标 × 2 + 这么多”就丢包追上。上限跟着目标放宽：抖动大时，
/// 早到的包本来就会比目标多出将近一个目标的量，不该当成积压去丢。
const AUDIO_MAX_EXTRA: Duration = Duration::from_millis(10);
/// 包的播放时刻比“积压上限”还晚这么多：不是积压，是序号往前乱跳了（对方重新开始计数、包被改坏等），
/// 按这个包重新定起点。以前这种包被当成积压丢掉，却把“最后的序号”记成了极大值，之后正常的包全被当成旧包丢掉，永久静音。
const AUDIO_RESYNC_AHEAD: Duration = Duration::from_secs(1);
/// 包比最后推进去的那个还早这么多：不是乱序晚到，是序号往回跳了（对方重新开始计数），按这个包重新定起点。
const AUDIO_RESYNC_BACK: Duration = Duration::from_millis(500);

/// 声音偏移为正时声音缓冲要多攒的量。
fn audio_extra(offset_ms: i32) -> Duration {
    Duration::from_millis(offset_ms.max(0) as u64)
}

fn ct(d: Duration) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(d.as_nanos() as u64)
}

/// 从 Opus 包的 TOC 字节算出这一包的时长（RFC 6716 第 3.1 节）。
fn opus_packet_duration(packet: &[u8]) -> Option<Duration> {
    let toc = *packet.first()?;
    let config = toc >> 3;
    let frame_us: u64 = match config {
        0..=11 => [10_000, 20_000, 40_000, 60_000][(config & 3) as usize],
        12..=15 => [10_000, 20_000][(config & 1) as usize],
        _ => [2_500, 5_000, 10_000, 20_000][(config & 3) as usize],
    };
    let frames: u64 = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u64::from(*packet.get(1)? & 0x3F),
    };
    (frames > 0).then(|| Duration::from_micros(frame_us * frames))
}

impl AudioPlayback {
    fn new() -> Result<Self> {
        let desc = "appsrc name=src is-live=true format=time do-timestamp=false max-buffers=0 max-bytes=0 max-time=0 \
                    caps=\"audio/x-opus,rate=48000,channels=2,channel-mapping-family=0\" ! \
                    opusdec plc=true ! audioconvert ! audioresample ! \
                    wasapi2sink low-latency=true sync=true buffer-time=20000 latency-time=10000";
        let pipeline = gst::parse::launch(desc)
            .context("创建声音播放管线失败")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("launch 结果不是 GstPipeline"))?;
        let appsrc = pipeline
            .by_name("src")
            .context("找不到音频 appsrc")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow::anyhow!("src 不是 AppSrc"))?;
        pipeline.set_latency(Some(gst::ClockTime::ZERO));
        pipeline.set_state(gst::State::Playing).context("启动声音播放失败")?;
        Ok(Self { pipeline, appsrc, jitter: AudioJitter::new() })
    }

    fn set_floor(&mut self, video_delay: Option<Duration>) {
        self.jitter.set_floor(video_delay);
    }

    fn set_extra(&mut self, extra: Duration) {
        self.jitter.set_extra(extra);
    }

    fn push(&mut self, seq: u32, payload: &[u8]) -> Result<()> {
        if let Some(bus) = self.pipeline.bus()
            && let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
            && let gst::MessageView::Error(e) = msg.view()
        {
            bail!("声音播放出错: {}", e.error());
        }
        let dur = ct(opus_packet_duration(payload).unwrap_or(Duration::from_millis(10)));
        let now = self.pipeline.current_running_time().unwrap_or(gst::ClockTime::ZERO);
        let Some((pts, discont)) = self.jitter.place(seq, dur, now) else {
            return Ok(());
        };

        let mut buffer = gst::Buffer::from_slice(payload.to_vec());
        {
            let b = buffer.get_mut().unwrap();
            b.set_pts(pts);
            b.set_duration(dur);
            if discont {
                b.set_flags(gst::BufferFlags::DISCONT);
            }
        }
        self.appsrc
            .push_buffer(buffer)
            .map_err(|e| anyhow::anyhow!("音频 push_buffer 失败: {e:?}"))?;
        Ok(())
    }
}

impl AudioJitter {
    fn new() -> Self {
        Self {
            target: AUDIO_TARGET_MIN,
            floor: AUDIO_TARGET_MIN,
            video_delay: None,
            extra: Duration::ZERO,
            base: None,
            last_index: None,
            discont: true,
            last_late: Instant::now(),
            stats: AudioJitterStats { max_target_ms: AUDIO_TARGET_MIN.as_millis() as u64, ..Default::default() },
        }
    }

    /// 画面的播放缓冲变了。变深了马上按新深度重新定起点（断一下）；
    /// 变浅了只放低下限，多出来的积压由“丢包追上”慢慢消化，不断音。
    fn set_floor(&mut self, video_delay: Option<Duration>) {
        self.video_delay = video_delay;
        let floor = self.floor_now();
        if floor > self.target {
            self.target = floor;
            self.base = None;
            self.stats.max_target_ms = self.stats.max_target_ms.max(floor.as_millis() as u64);
        }
        self.floor = floor;
    }

    fn floor_now(&self) -> Duration {
        self.video_delay.unwrap_or(Duration::ZERO).clamp(AUDIO_TARGET_MIN, AUDIO_FLOOR_MAX) + self.extra
    }

    /// 用户把声音延后量改了：马上按新深度重新定起点（断一下），调的时候立刻听得出差别。
    fn set_extra(&mut self, extra: Duration) {
        if extra == self.extra {
            return;
        }
        self.extra = extra;
        self.floor = self.floor_now();
        self.target = self.floor;
        self.base = None;
        diag::log!("win-client: audio buffer now {} ms (user delay {} ms)", self.target.as_millis(), extra.as_millis());
        self.stats.max_target_ms = self.stats.max_target_ms.max(self.target.as_millis() as u64);
    }

    fn rebase(&mut self, seq: u32, now: gst::ClockTime) {
        self.base = Some((seq, now + ct(self.target)));
        self.last_index = None;
        self.discont = true;
    }

    /// 序号乱跳：按这个包重新定起点（不加深缓冲，这不是网络抖动）。
    fn resync(&mut self, seq: u32, now: gst::ClockTime, why: &str) {
        self.stats.resynced += 1;
        // 只记前几次，序号一直乱跳时不刷屏
        if self.stats.resynced <= 5 {
            diag::warn!("win-client: audio sequence jumped ({why}), resyncing at seq {seq}");
        }
        self.rebase(seq, now);
    }

    /// 第 `seq` 号包（时长 `dur`）现在（管线运行时间 `now`）到了：返回它的播放时间戳和是否要标 DISCONT；
    /// 该丢掉时返回 None。
    ///
    /// 序号按“相对起点的有符号差”比较（`wrapping_sub` 后当 i32），`u32` 绕回 0 时照样连续。
    fn place(&mut self, seq: u32, dur: gst::ClockTime, now: gst::ClockTime) -> Option<(gst::ClockTime, bool)> {
        // 一段时间没有来晚的包：缓冲变浅一档（多出来的积压由下面的“丢包追上”消化）
        if self.target > self.floor && self.last_late.elapsed() >= AUDIO_TARGET_DECAY_AFTER {
            self.target = self.target.saturating_sub(AUDIO_TARGET_STEP_DOWN).max(self.floor);
            self.last_late = Instant::now();
        }

        if self.base.is_none() {
            self.rebase(seq, now);
        }
        let (base_seq, base_pts) = self.base.unwrap();
        // 序号差按有符号算：比起点还早的（乱序晚到）是负数
        let index = i64::from(seq.wrapping_sub(base_seq) as i32);
        if index < 0 || self.last_index.is_some_and(|last| index <= last) {
            // 比最后推进去的早多少帧（没推过时和起点比）
            let back = self.last_index.unwrap_or(0).max(0) - index;
            if dur.nseconds().saturating_mul(back.unsigned_abs()) <= AUDIO_RESYNC_BACK.as_nanos() as u64 {
                self.stats.dropped_old += 1;
                return None;
            }
            // 往回跳了一大截：对方重新开始计数了，不然之后的包要等很久才会被当成新包
            self.resync(seq, now, "backward");
        } else {
            // 起点 + index 帧；算溢出了也当作序号乱跳
            let pts = dur
                .nseconds()
                .checked_mul(index as u64)
                .and_then(|off| base_pts.nseconds().checked_add(off))
                .map(gst::ClockTime::from_nseconds);
            let backlog_limit = now + ct(self.target * 2 + AUDIO_MAX_EXTRA);
            match pts {
                Some(pts) if pts < now + ct(AUDIO_MIN_LEAD) => {
                    // 来晚了：缓冲加深一档，按这个包重新定起点
                    self.stats.rebased_late += 1;
                    self.target =
                        (self.target + AUDIO_TARGET_STEP_UP).min(AUDIO_TARGET_MAX.max(self.floor + AUDIO_TARGET_STEP_UP * 4));
                    self.stats.max_target_ms = self.stats.max_target_ms.max(self.target.as_millis() as u64);
                    self.last_late = Instant::now();
                    self.rebase(seq, now);
                }
                Some(pts) if pts <= backlog_limit => {}
                Some(pts) if pts <= backlog_limit + ct(AUDIO_RESYNC_AHEAD) => {
                    // 积压太多：丢掉这一包，起点前移一帧，后面的包接上不留空当
                    self.stats.dropped_backlog += 1;
                    self.base = Some((base_seq, base_pts.saturating_sub(dur)));
                    self.last_index = Some(index);
                    return None;
                }
                _ => {
                    // 比积压上限还晚一大截：序号往前乱跳了
                    self.resync(seq, now, "forward");
                }
            }
        }
        let (base_seq, base_pts) = self.base.unwrap();
        let index = i64::from(seq.wrapping_sub(base_seq) as i32);
        self.last_index = Some(index);
        let pts = base_pts + dur * index as u64;
        let discont = std::mem::take(&mut self.discont);
        self.stats.pushed += 1;
        Some((pts, discont))
    }
}

impl Drop for AudioPlayback {
    fn drop(&mut self) {
        let s = self.jitter.stats;
        diag::log!(
            "win-client: audio jitter buffer pushed={} late_rebase={} backlog_drop={} old_drop={} resync={} max_target_ms={} final_target_ms={}",
            s.pushed,
            s.rebased_late,
            s.dropped_backlog,
            s.dropped_old,
            s.resynced,
            s.max_target_ms,
            self.jitter.target.as_millis()
        );
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

type Pending = Arc<Mutex<HashMap<u64, (u32, u64, Instant)>>>;

/// 等着准点送去解码的一帧（均衡、流畅模式，见 `stream_client::playout`）。
struct PacedFrame {
    appsrc: gst_app::AppSrc,
    buf: gst::Buffer,
    pts_ns: u64,
    frame_id: u32,
    capture_ts_us: u64,
    due: Option<Instant>,
}

/// 把一帧交给解码管线，并记下送进去的时刻（算解码耗时用）。
fn push_paced(pending: &Pending, job: PacedFrame) {
    pending.lock().unwrap().insert(job.pts_ns, (job.frame_id, job.capture_ts_us, Instant::now()));
    // 管线已经换掉（换编码、清积压）时会推不进去，这一帧本来也不要了
    let _ = job.appsrc.push_buffer(job.buf);
}

/// 准点送帧的线程：按到期时刻睡到点再送。
///
/// 不放在会话循环里做：那边 10 ms 才转一圈，Windows 上 tokio 的定时器精度还只有约 16 ms，
/// 准点送就没意义了。`std::thread::sleep` 在 Windows 上用高精度定时器（误差约 1 ms）。
/// 线程在发送端（`WinVideoSink`）丢掉时退出，退出前把准点情况写进日志。
fn spawn_video_pacer(pending: Pending, inflight: Arc<AtomicUsize>) -> std::sync::mpsc::Sender<PacedFrame> {
    let (tx, rx) = std::sync::mpsc::channel::<PacedFrame>();
    let _ = std::thread::Builder::new().name("ggyc-video-pacer".into()).spawn(move || {
        let (mut sent, mut late, mut max_late_ms) = (0u64, 0u64, 0.0f64);
        let mut last_log = Instant::now();
        for job in rx {
            if let Some(due) = job.due {
                let now = Instant::now();
                if due > now {
                    std::thread::sleep(due - now);
                }
                let late_ms = Instant::now().saturating_duration_since(due).as_secs_f64() * 1000.0;
                if late_ms > 2.0 {
                    late += 1;
                }
                max_late_ms = max_late_ms.max(late_ms);
            }
            push_paced(&pending, job);
            sent += 1;
            inflight.fetch_sub(1, Ordering::Relaxed);
            if last_log.elapsed() >= Duration::from_secs(10) {
                last_log = Instant::now();
                diag::log!("win-client: video pacer sent={sent} late_over_2ms={late} max_late_ms={max_late_ms:.1}");
            }
        }
        diag::log!("win-client: video pacer sent={sent} late_over_2ms={late} max_late_ms={max_late_ms:.1}");
    });
    tx
}

pub struct WinVideoSink {
    shared: Arc<Shared>,
    /// 由 `WinVideoSink::new`（CLI 路径）自建窗口时持有；由 `WinSessionHandle::attach_sink` 挂载时为 `None`。
    owned_window: Option<WinSessionHandle>,
    chain: Option<Chain>,
    pending_push: Pending,
    decoded_samples: Arc<Mutex<VecDeque<DecodeSample>>>,
    keyframe_needed: bool,
    backlog_resets: u32,
    /// 选了别的解码显卡后发生积压清空的时刻；短时间内两次就退回默认显卡
    chosen_decoder_reset_at: Option<(u32, Instant)>,
    input_rx: Option<mpsc::UnboundedReceiver<InputEvent>>,
    audio: Option<AudioPlayback>,
    audio_failed: bool,
    title_at: Option<Instant>,
    finished: bool,
    /// 准点送帧的线程（第一次要准点送时才开）和还在它手里的帧数
    pacer: Option<std::sync::mpsc::Sender<PacedFrame>>,
    pacer_inflight: Arc<AtomicUsize>,
    /// 画面的播放缓冲（声音跟着攒）
    playout_delay: Option<Duration>,
    /// 声音偏移（毫秒，正数声音更晚；负数时把画面推迟这么多）
    audio_offset_ms: i32,
}

impl WinVideoSink {
    /// CLI 模式入口：直接以串流态打开窗口并挂载解码管线。
    pub fn new(title: &str, control: bool) -> Result<Self> {
        let handle = WinSessionHandle::open(title, control, true, SessionStage::Streaming, None)?;
        let mut sink = handle.attach_sink()?;
        sink.owned_window = Some(handle);
        Ok(sink)
    }

    fn build_chain(&self, codec: Codec, decoder_device: Option<u32>) -> Result<Chain> {
        let (media, parser, default_dec, dec_props) =
            decode_elements(codec).with_context(|| format!("Windows 端不支持解码 {codec}"))?;
        // 选了别的显卡、而且那块显卡能解这个格式时用它，否则用默认的
        let dec = decoder_device
            .and_then(|device| {
                crate::gpus::available_decoders().iter().find(|d| d.device == device)?.element(codec)
            })
            .filter(|name| gst::ElementFactory::find(name).is_some())
            .unwrap_or_else(|| default_dec.to_string());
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
        // 画到标题栏以下的视频子窗口里；没有子窗口时退回主窗口
        let target = match self.shared.video_host.load(Ordering::Relaxed) {
            0 => self.shared.hwnd.load(Ordering::Relaxed),
            host => host,
        };
        unsafe { overlay.set_window_handle(target) };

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
                            diag::log!("win-client: decoder output size {w}x{h}");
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
        diag::log!("win-client: playback pipeline started: {desc}");
        Ok(Chain { codec, decoder_device, pipeline, appsrc })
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
        self.push_encoded_at(frame, None)
    }

    fn set_playout_delay(&mut self, delay: Option<Duration>) {
        self.playout_delay = delay;
        if let Some(audio) = &mut self.audio {
            audio.set_floor(delay);
        }
    }

    fn set_audio_offset(&mut self, ms: i32) {
        self.audio_offset_ms = ms;
        if let Some(audio) = &mut self.audio {
            audio.set_extra(audio_extra(ms));
        }
    }

    fn push_encoded_at(&mut self, frame: &CompletedFrame, due: Option<Instant>) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        // 声音偏移为负（要声音更早）：声音已经在尽快播，只能把画面推迟同样多
        let due = match self.audio_offset_ms {
            ms if ms < 0 => Some(due.unwrap_or_else(Instant::now) + Duration::from_millis(ms.unsigned_abs().into())),
            _ => due,
        };
        let decoder_device = *self.shared.decoder_device.lock().unwrap();
        if self.chain.as_ref().is_none_or(|c| c.codec != frame.codec || c.decoder_device != decoder_device) {
            if !frame.is_keyframe {
                self.keyframe_needed = true;
                return Ok(());
            }
            self.chain = None;
            self.chain = Some(self.build_chain(frame.codec, decoder_device)?);
        }
        let (backlog, oldest_wait) = {
            let map = self.pending_push.lock().unwrap();
            let oldest = map.values().map(|v| v.2).min();
            (map.len(), oldest.map_or(Duration::ZERO, |t| t.elapsed()))
        };
        if backlog > MAX_DECODE_BACKLOG && oldest_wait > MAX_DECODE_WAIT {
            self.backlog_resets += 1;
            diag::warn!(
                "client: decode backlog of {backlog} frames, flushing and waiting for keyframe (resets={})",
                self.backlog_resets
            );
            // 用的是手动选的解码显卡、而且 30 秒内第二次清空：这块显卡跟不上，退回默认的，免得一直闪
            if let Some(device) = decoder_device {
                if self.chosen_decoder_reset_at.is_some_and(|(d, t)| d == device && t.elapsed() < Duration::from_secs(30)) {
                    diag::warn!("client: decoder device {device} cannot keep up, switching back to the default GPU");
                    *self.shared.decoder_device.lock().unwrap() = None;
                    self.chosen_decoder_reset_at = None;
                } else {
                    self.chosen_decoder_reset_at = Some((device, Instant::now()));
                }
            }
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
        let mut buf = gst::Buffer::from_mut_slice(frame.payload.to_vec());
        {
            let buf_ref = buf.get_mut().unwrap();
            buf_ref.set_pts(gst::ClockTime::from_nseconds(pts_ns));
            buf_ref.set_flags(gst::BufferFlags::MARKER);
        }
        let job = PacedFrame {
            appsrc: chain.appsrc.clone(),
            buf,
            pts_ns,
            frame_id: frame.frame_id,
            capture_ts_us: frame.capture_ts_us,
            due,
        };
        // 要准点送，或者准点线程手里还有帧（刚切回低延迟）：都交给它，保证按顺序
        if due.is_some() || self.pacer_inflight.load(Ordering::Relaxed) > 0 {
            let (pending, inflight) = (self.pending_push.clone(), self.pacer_inflight.clone());
            let tx = self.pacer.get_or_insert_with(|| spawn_video_pacer(pending, inflight));
            self.pacer_inflight.fetch_add(1, Ordering::Relaxed);
            if let Err(err) = tx.send(job) {
                self.pacer_inflight.fetch_sub(1, Ordering::Relaxed);
                self.pacer = None;
                push_paced(&self.pending_push, err.0);
            }
        } else {
            push_paced(&self.pending_push, job);
        }
        Ok(())
    }

    fn drain_decode_samples(&mut self) -> Vec<DecodeSample> {
        self.decoded_samples.lock().unwrap().drain(..).collect()
    }

    fn update_hud(&mut self, hud: &HudSnapshot) {
        self.shared.audio_enabled.store(hud.audio_enabled, Ordering::Relaxed);
        *self.shared.hud.lock().unwrap() = Some(hud.clone());
        self.shared.suggest_lower_profile(hud);
        self.shared.request_overlay_refresh();

        if self.title_at.is_some_and(|t| t.elapsed().as_millis() < 500) {
            return;
        }
        self.title_at = Some(Instant::now());
        let ms = |v: Option<f64>| v.map_or("-".to_string(), |v| format!("{v:.1}"));
        let control = if self.shared.control.load(Ordering::Relaxed) { "控制中" } else { "仅观看" };
        let stats = format!("{}  ·  RTT {} ms  ·  {:.1} Mbps  ·  {control}", hud.profile_label, ms(hud.rtt_ms), hud.rx_mbps);
        // 任务栏上的标题；自绘标题栏里设备名加粗、这一串统计用灰字跟在后面
        *self.shared.title.lock().unwrap() = format!("GG远程 — {}  {stats}", self.shared.device_name);
        *self.shared.caption_sub.lock().unwrap() = stats;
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

    fn push_audio(&mut self, seq: u32, payload: &[u8]) {
        if self.audio_failed || self.finished || !self.shared.audio_enabled.load(Ordering::Relaxed) {
            return;
        }
        if self.audio.is_none() {
            match AudioPlayback::new() {
                Ok(mut playback) => {
                    diag::log!("win-client: audio playback started");
                    playback.set_floor(self.playout_delay);
                    playback.set_extra(audio_extra(self.audio_offset_ms));
                    self.audio = Some(playback)
                }
                Err(err) => {
                    diag::warn!("client: audio unavailable for this session: {err:#}");
                    self.audio_failed = true;
                    return;
                }
            }
        }
        if let Some(playback) = &mut self.audio
            && let Err(err) = playback.push(seq, payload)
        {
            diag::warn!("client: audio playback stopped: {err:#}");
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
        // 准点线程收完手里的帧就退出
        self.pacer = None;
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


#[cfg(test)]
mod opus_toc_tests {
    use super::opus_packet_duration;
    use std::time::Duration;

    #[test]
    fn reads_frame_length_from_toc() {
        // CELT 全频带 10 ms（config 30），单帧
        assert_eq!(opus_packet_duration(&[0xF0, 0]), Some(Duration::from_millis(10)));
        // CELT 全频带 5 ms（config 29）
        assert_eq!(opus_packet_duration(&[0xE8, 0]), Some(Duration::from_millis(5)));
        // SILK 窄带 20 ms（config 1），两帧
        assert_eq!(opus_packet_duration(&[0x09, 0]), Some(Duration::from_millis(40)));
        // 任意帧数（code 3），3 帧 × 10 ms
        assert_eq!(opus_packet_duration(&[0xF3, 0x03]), Some(Duration::from_millis(30)));
        assert_eq!(opus_packet_duration(&[]), None);
    }
}

#[cfg(test)]
mod audio_jitter_tests {
    use super::*;

    const DUR: gst::ClockTime = gst::ClockTime::from_mseconds(10);

    /// 依次送 `seqs`，每个包隔 10 ms 到达（从 `t0` 开始），返回每个包是否被推进去。
    fn feed(j: &mut AudioJitter, t0: u64, seqs: impl IntoIterator<Item = u32>) -> Vec<bool> {
        seqs.into_iter()
            .enumerate()
            .map(|(i, seq)| j.place(seq, DUR, gst::ClockTime::from_mseconds(t0 + i as u64 * 10)).is_some())
            .collect()
    }

    #[test]
    fn steady_stream_is_pushed_with_increasing_pts() {
        let mut j = AudioJitter::new();
        let mut last = None;
        for i in 0..50u32 {
            let (pts, discont) = j.place(100 + i, DUR, gst::ClockTime::from_mseconds(u64::from(i) * 10)).unwrap();
            assert_eq!(discont, i == 0);
            assert!(last.is_none_or(|l| pts > l));
            last = Some(pts);
        }
        assert_eq!(j.stats.pushed, 50);
    }

    #[test]
    fn slightly_reordered_packet_is_dropped_as_old() {
        let mut j = AudioJitter::new();
        assert_eq!(feed(&mut j, 0, [10, 11, 12, 11, 13]), [true, true, true, false, true]);
        assert_eq!(j.stats.dropped_old, 1);
        assert_eq!(j.stats.resynced, 0);
    }

    #[test]
    fn huge_forward_jump_resyncs_instead_of_muting() {
        let mut j = AudioJitter::new();
        assert!(feed(&mut j, 0, 0..20).iter().all(|&ok| ok));
        // 序号往前跳了一大截，然后按新序号继续
        let jumped: Vec<u32> = (0..50).map(|i| 1_000_000 + i).collect();
        let pushed = feed(&mut j, 200, jumped);
        assert!(pushed.iter().all(|&ok| ok), "{pushed:?}");
        assert_eq!(j.stats.resynced, 1);
    }

    #[test]
    fn single_bogus_forward_packet_does_not_mute_following_packets() {
        let mut j = AudioJitter::new();
        assert!(feed(&mut j, 0, 0..20).iter().all(|&ok| ok));
        // 一个序号坏掉的包，之后接着原来的序号：后面的包不能全被当成旧包丢掉
        let mut seqs = vec![0x7FFF_0000u32];
        seqs.extend(20..60);
        let pushed = feed(&mut j, 200, seqs);
        assert!(pushed.iter().skip(1).all(|&ok| ok), "{pushed:?}");
        assert!(j.stats.dropped_old == 0, "{:?}", j.stats);
    }

    #[test]
    fn sequence_restart_resyncs() {
        let mut j = AudioJitter::new();
        assert!(feed(&mut j, 0, 5000..5020).iter().all(|&ok| ok));
        // 对方重新从 0 开始计数
        let pushed = feed(&mut j, 200, 0..30);
        assert!(pushed.iter().all(|&ok| ok), "{pushed:?}");
        assert_eq!(j.stats.resynced, 1);
    }

    #[test]
    fn sequence_wraparound_is_continuous() {
        let mut j = AudioJitter::new();
        let seqs: Vec<u32> = (0..40u32).map(|i| (u32::MAX - 19).wrapping_add(i)).collect();
        let pushed = feed(&mut j, 0, seqs);
        assert!(pushed.iter().all(|&ok| ok), "{pushed:?}");
        assert_eq!(j.stats.resynced, 0);
        assert_eq!(j.stats.rebased_late, 0);
    }

    #[test]
    fn moderate_backlog_is_still_dropped_to_catch_up() {
        let mut j = AudioJitter::new();
        assert!(j.place(0, DUR, gst::ClockTime::ZERO).is_some());
        // 一下子来了一串（对方时钟快 / 突发）：超出积压上限的那些丢掉追上，不算序号乱跳
        let burst: Vec<bool> = (1..12).map(|seq| j.place(seq, DUR, gst::ClockTime::ZERO).is_some()).collect();
        assert!(burst.iter().any(|&ok| !ok), "{burst:?}");
        assert!(j.stats.dropped_backlog > 0);
        assert_eq!(j.stats.resynced, 0);
    }
}
