//! Windows 控制端：原生视频窗口、D3D11/D3D12 硬解上屏、键鼠采集、远端光标、声音播放，
//! 以及覆盖在视频上的顶部滑出工具条、右下角状态角标、连接进度与失败诊断页。
//!
//! - 窗口与叠加层由 [`WinSessionHandle`] 持有，可在发起连接前立刻打开并在重连/重试时复用。
//! - 媒体管线由 [`WinVideoSink`] 持有，连上后绑定到同一窗口并在断开时拆除。
//! - 快捷键（默认 Ctrl+左 Alt，可在设置中切回 Ctrl+Alt+Shift，一次只启用一组）：
//!   `~`（Esc 下方键）循环切屏，`1`～`4` 直达屏 1～4，Z 开关控制，F 切换全屏，Q 退出。

use crate::decoder::decode_elements;
use parking_lot::Mutex;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ptr::{null, null_mut},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app as gst_app;
use gstreamer_video::prelude::*;
use stream_client::{DecodeSample, HudSnapshot, ProfileChange, UiAction, VideoSink};
use stream_proto::{
    Codec, CompletedFrame, CursorShape, InputEvent, MouseButton, input::hid_to_win_scancode,
};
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
        Input::{
            GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTHEADER, RID_INPUT,
            RIM_TYPEMOUSE,
            KeyboardAndMouse::{
                GetCapture, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
            },
        },
        WindowsAndMessaging::*,
    },
};

use crate::layered::{Composed, compose, present_handle, render_content};
use crate::overlay::{
    CaptionButton, caption_buttons, caption_height, paint_caption, window_scale,
    ConnectStep, HitRect, MainButtonKind, STATS_COMPACT_H, STATS_COMPACT_W, SessionStage,
    SessionWindowEvent, TOOLBAR_HEIGHT, TOOLBAR_TOP_MARGIN, ToolbarDrawInfo, ToolbarItemKind, copy_text_to_clipboard,
    paint_stage_screen, paint_stats_badge, paint_toolbar, pt_in_rect, show_quality_menu, show_stats_menu, QualityChoice,
    StatsMode,
    show_special_keys_menu, sync_overlay_positions, update_toolbar_auto_visibility, wide, place_toolbar,
    toolbar_opacity, place_handle, handle_drag_center, HANDLE_W,
    effective_monitor_index, next_monitor_index, nth_monitor_index,
};
use stream_client::window::ShortcutPrefix;

/// 鼠标离开窗口（`TrackMouseEvent` 请求的通知）。windows-sys 没有把它放在已启用的模块里。
const WM_MOUSELEAVE: u32 = 0x02A3;
/// 状态角标的样子，本次运行里记住（下一次连接沿用）。默认详细。
static LAST_STATS_MODE: AtomicU8 = AtomicU8::new(2);

const WM_APP_QUIT: u32 = WM_APP + 1;
const WM_APP_CURSOR: u32 = WM_APP + 2;
const WM_APP_TITLE: u32 = WM_APP + 3;
const WM_APP_REFRESH_OVERLAYS: u32 = WM_APP + 4;
/// 键盘钩子线程识别到快捷键后，交给界面线程去做（wparam 是 HOTKEY_*）。
const WM_APP_HOTKEY: u32 = WM_APP + 5;
/// 后台绘制线程合成好了工具条 / 状态角标的新一帧，交给窗口线程贴上去（`UpdateLayeredWindow`）。
const WM_APP_PRESENT: u32 = WM_APP + 6;
const WM_APP_ACTIVATE: u32 = WM_APP + 7;
const WM_APP_CURSOR_POSITION: u32 = WM_APP + 8;
const WM_APP_RELATIVE_MOUSE: u32 = WM_APP + 9;
const HOTKEY_CONTROL: usize = 1;
const HOTKEY_FULLSCREEN: usize = 2;
const HOTKEY_QUIT: usize = 3;
const HOTKEY_CYCLE_MONITOR: usize = 4;
const HOTKEY_MONITOR_1: usize = 5;
const HOTKEY_MONITOR_2: usize = 6;
const HOTKEY_MONITOR_3: usize = 7;
const HOTKEY_MONITOR_4: usize = 8;
const HOTKEY_RELATIVE_MOUSE: usize = 9;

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

use stream_client::window::lower_profile;

/// 降档提示在工具条上留多久；提示过一次之后这么久里不再提示（用户没理会就别一直打扰）。
const SUGGEST_SHOW: Duration = Duration::from_secs(10);
const SUGGEST_QUIET: Duration = Duration::from_secs(300);

const HID_F: u16 = 0x09;
const HID_M: u16 = 0x10;
const HID_Q: u16 = 0x14;
const HID_Z: u16 = 0x1D;
const HID_1: u16 = 0x1E;
const HID_2: u16 = 0x1F;
const HID_3: u16 = 0x20;
const HID_4: u16 = 0x21;
const HID_GRAVE: u16 = 0x35; // Esc 下方 ` / ~ 物理键（Set 1 scancode 0x29）

const HID_LCTRL: u16 = 0xE0;
const HID_LSHIFT: u16 = 0xE1;
const HID_LALT: u16 = 0xE2;
const HID_LGUI: u16 = 0xE3;
const HID_RCTRL: u16 = 0xE4;
const HID_RSHIFT: u16 = 0xE5;
const HID_RALT: u16 = 0xE6;
const HID_RGUI: u16 = 0xE7;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAction {
    PassLocal,
    Swallow(Option<usize>),
    ForwardRemote,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KeyOutcome {
    release_remote: bool,
    action: KeyAction,
}

fn is_modifier(hid: u16) -> bool {
    (HID_LCTRL..=HID_RGUI).contains(&hid)
}

fn prefix_matches(modifiers: &HashSet<u16>, prefix: ShortcutPrefix) -> bool {
    let ctrl = modifiers.contains(&HID_LCTRL) || modifiers.contains(&HID_RCTRL);
    let shift = modifiers.contains(&HID_LSHIFT) || modifiers.contains(&HID_RSHIFT);
    let lalt = modifiers.contains(&HID_LALT);
    let ralt = modifiers.contains(&HID_RALT);
    let gui = modifiers.contains(&HID_LGUI) || modifiers.contains(&HID_RGUI);
    match prefix {
        // 只匹配完整组合：允许左/右 Ctrl + 左 Alt；禁止右 Alt（AltGr）、Shift、Win。
        ShortcutPrefix::CtrlLeftAlt => ctrl && lalt && !ralt && !shift && !gui,
        // 旧组合：Ctrl + Alt + Shift；禁止额外 Win。
        ShortcutPrefix::CtrlAltShift => ctrl && (lalt || ralt) && shift && !gui,
    }
}

fn hotkey_for_hid(hid: u16) -> Option<usize> {
    match hid {
        HID_GRAVE => Some(HOTKEY_CYCLE_MONITOR),
        HID_1 => Some(HOTKEY_MONITOR_1),
        HID_2 => Some(HOTKEY_MONITOR_2),
        HID_3 => Some(HOTKEY_MONITOR_3),
        HID_4 => Some(HOTKEY_MONITOR_4),
        HID_Z => Some(HOTKEY_CONTROL),
        HID_F => Some(HOTKEY_FULLSCREEN),
        HID_M => Some(HOTKEY_RELATIVE_MOUSE),
        HID_Q => Some(HOTKEY_QUIT),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelativeMouseOverride {
    Auto = 0,
    ForceOn = 1,
    ForceOff = 2,
}

impl RelativeMouseOverride {
    fn to_u8(self) -> u8 {
        self as u8
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::ForceOn,
            2 => Self::ForceOff,
            _ => Self::Auto,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn should_lock_relative_mouse(
    host_supported: bool,
    streaming: bool,
    control: bool,
    active_window: bool,
    menu_open: bool,
    in_size_move: bool,
    rearm: bool,
    cursor_visible: bool,
    override_mode: RelativeMouseOverride,
) -> bool {
    if !(host_supported && streaming && control && active_window && !menu_open && !in_size_move && !rearm) {
        return false;
    }
    match override_mode {
        RelativeMouseOverride::Auto => !cursor_visible,
        RelativeMouseOverride::ForceOn => true,
        RelativeMouseOverride::ForceOff => false,
    }
}

/// 在光标当前位置构造 1×1 的裁剪矩形（先夹到 `bounds` 内），避免把光标强行瞬移到画面中央。
fn clip_rect_at_cursor(pt: POINT, bounds: RECT) -> Option<RECT> {
    if bounds.right <= bounds.left || bounds.bottom <= bounds.top {
        return None;
    }
    let x = pt.x.clamp(bounds.left, bounds.right - 1);
    let y = pt.y.clamp(bounds.top, bounds.bottom - 1);
    Some(RECT { left: x, top: y, right: x + 1, bottom: y + 1 })
}

/// 去掉画面顶上会被工具条盖住的一截：光标锁在那里的话，游戏里的点击会点到工具条上。
/// 画面太矮时至少留最下面一行。
fn below_toolbar(picture: RECT, toolbar_bottom: i32) -> RECT {
    RECT { top: picture.top.max(toolbar_bottom.min(picture.bottom - 1)), ..picture }
}

/// 相对鼠标游戏模式下仍保留长按连发的编辑与导航键。
fn is_repeat_friendly_key(hid: u16) -> bool {
    matches!(hid, 0x28 | 0x2A | 0x2B | 0x4B | 0x4C | 0x4E | 0x4F..=0x52 | 0x58)
}

#[derive(Debug, Default)]
struct KeyboardState {
    modifiers: HashSet<u16>,
    remote: HashSet<u16>,
    local_passed: HashSet<u16>,
    swallowed: HashSet<u16>,
}

impl KeyboardState {
    fn handle_key(
        &mut self,
        hid: u16,
        down: bool,
        control: bool,
        prefix: ShortcutPrefix,
        suppress_repeat: bool,
    ) -> KeyOutcome {
        if !down {
            if is_modifier(hid) {
                self.modifiers.remove(&hid);
            }
            if self.swallowed.remove(&hid) {
                return KeyOutcome { release_remote: false, action: KeyAction::Swallow(None) };
            }
            if self.remote.remove(&hid) {
                return KeyOutcome { release_remote: false, action: KeyAction::ForwardRemote };
            }
            self.local_passed.remove(&hid);
            return KeyOutcome { release_remote: false, action: KeyAction::PassLocal };
        }

        if self.swallowed.contains(&hid) {
            return KeyOutcome { release_remote: false, action: KeyAction::Swallow(None) };
        }

        if !is_modifier(hid)
            && !self.remote.contains(&hid)
            && !self.local_passed.contains(&hid)
            && prefix_matches(&self.modifiers, prefix)
            && let Some(which) = hotkey_for_hid(hid)
        {
            self.swallowed.insert(hid);
            let release_remote = !self.remote.is_empty();
            if release_remote {
                self.swallowed.extend(self.remote.drain());
            }
            return KeyOutcome { release_remote, action: KeyAction::Swallow(Some(which)) };
        }

        if is_modifier(hid) {
            self.modifiers.insert(hid);
        }

        if control {
            if self.local_passed.contains(&hid) {
                KeyOutcome { release_remote: false, action: KeyAction::PassLocal }
            } else if suppress_repeat && !is_repeat_friendly_key(hid) && self.remote.contains(&hid) {
                KeyOutcome { release_remote: false, action: KeyAction::Swallow(None) }
            } else {
                self.remote.insert(hid);
                KeyOutcome { release_remote: false, action: KeyAction::ForwardRemote }
            }
        } else if self.remote.contains(&hid) {
            KeyOutcome { release_remote: false, action: KeyAction::Swallow(None) }
        } else {
            self.local_passed.insert(hid);
            KeyOutcome { release_remote: false, action: KeyAction::PassLocal }
        }
    }

    fn on_control_disabled(&mut self) -> bool {
        let had = !self.remote.is_empty();
        self.swallowed.extend(self.remote.drain());
        had
    }

    fn on_kill_focus(&mut self) -> bool {
        let had_remote = !self.remote.is_empty();
        self.modifiers.clear();
        self.remote.clear();
        self.local_passed.clear();
        self.swallowed.clear();
        had_remote
    }
}

/// 窗口线程和会话线程共用的状态。
struct Shared {
    hwnd: AtomicUsize,
    /// 放视频的子窗口：铺满标题栏以下的区域，视频输出元素画在它里面。
    video_host: AtomicUsize,
    /// 鼠标正停在哪个标题栏按钮上。
    caption_hover: Mutex<Option<CaptionButton>>,
    /// 在哪个标题栏按钮上按下了左键
    caption_pressed: Mutex<Option<CaptionButton>>,
    /// 标题栏里设备名后面的灰字（档位、延迟、码率、控制状态），串流时更新。
    caption_sub: Mutex<String>,
    toolbar_hwnd: AtomicUsize,
    stats_hwnd: AtomicUsize,
    device_name: String,
    input_tx: Mutex<Option<stream_client::LocalInputSender>>,
    actions: Mutex<VecDeque<UiAction>>,
    window_events: Mutex<VecDeque<SessionWindowEvent>>,
    stage: Mutex<SessionStage>,
    hud: Mutex<Option<HudSnapshot>>,
    control: AtomicBool,
    audio_enabled: AtomicBool,
    clipboard_ctrl: Mutex<Option<crate::clipboard::WinClientClipboardControl>>,
    /// 测试用：解码用的显卡（`gpus::available_decoders` 里的 device），None 为默认
    decoder_device: Mutex<Option<u32>>,
    toolbar_pinned: AtomicBool,
    toolbar_visible: AtomicBool,
    /// 工具条滑入滑出的动画；`toolbar_visible` 是它要去的方向
    toolbar_anim: Mutex<ToolbarAnim>,
    /// [`ANIM_TIMER`] 开着没有
    anim_timer: AtomicBool,
    /// 线路带不动时的降档建议：(建议的档位, 按钮上的名字, 显示到什么时候)
    suggest: Mutex<Option<(ProfileChange, String, Instant)>>,
    /// 这之前不再提示降档
    suggest_quiet_until: Mutex<Option<Instant>>,
    /// 上一次 HUD 里主机是否说线路带不动（只在变成“带不动”的那一下提示）
    was_limited: AtomicBool,
    /// 状态角标的样子（[`StatsMode`]），用户在“信息”菜单里选
    stats_mode: AtomicU8,
    /// 用户换了角标样子时通知（图形界面用来按设备记住）
    #[allow(clippy::type_complexity)] // 仅此一处用到，不值得单独起类型别名
    on_stats_mode: Mutex<Option<Box<dyn Fn(StatsMode) + Send + Sync>>>,
    /// 点工具条“文件传输”时调用；没注册就不显示这个按钮
    #[allow(clippy::type_complexity)]
    on_file_transfer: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    menu_open: AtomicBool,
    video_w: AtomicU32,
    video_h: AtomicU32,
    cursor_src: Mutex<Option<(CursorShape, u32)>>,
    hcursor: AtomicUsize,
    system_cursor: AtomicUsize,
    cursor_visible: AtomicBool,
    host_relative_mouse: AtomicBool,
    relative_mouse_locked: AtomicBool,
    relative_mouse_override: AtomicU8,
    relative_mouse_rearm: AtomicBool,
    in_size_move: AtomicBool,
    /// 仅观看时的远端光标，独立于本机鼠标和视频解码器。
    view_cursor_hwnd: AtomicUsize,
    view_cursor_position: Mutex<Option<stream_client::RemoteCursorPosition>>,
    view_cursor_frame: Mutex<Option<view_cursor::Frame>>,
    title: Mutex<String>,
    keyboard: Mutex<KeyboardState>,
    shortcut_prefix: AtomicU8,
    /// 最近手动切屏的目标和发起时刻：在主机回传新状态前，避免 250 ms 的 HUD 刷新把按钮高亮滚回去。
    pending_monitor: Mutex<Option<(i32, Instant)>>,
    windowed: Mutex<Option<(isize, RECT, RECT)>>,
    /// 已经告诉远端按下、还没告诉它松开的鼠标键（按 [`MouseButton`] 的序号占位）
    remote_buttons: AtomicU8,
    scan_to_hid: HashMap<(u16, bool), u16>,
    main_hits: Mutex<Vec<HitRect<MainButtonKind>>>,
    main_hover: Mutex<Option<MainButtonKind>>,
    /// 在进度页哪个按钮上按下的，松开时还在它上面才算点击
    main_pressed: Mutex<Option<MainButtonKind>>,
    toolbar_hits: Mutex<Vec<HitRect<ToolbarItemKind>>>,
    /// 工具条上次重画时的内容摘要，没变就不重画。
    toolbar_key: Mutex<String>,
    /// 每个浮层至多保留一个待绘制请求。窗口销毁前停止工作线程。
    renderer: Mutex<Option<OverlayWorker>>,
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

thread_local! {
    // 每个会话有自己的窗口线程。主窗口和三个浮层的窗口过程都在创建它们的线程上执行，
    // 包括 CreateWindowExW 还没返回 HWND 时同步发来的消息。
    static WINDOW_SESSION: std::cell::OnceCell<Arc<Shared>> = const { std::cell::OnceCell::new() };
}

fn current() -> Option<Arc<Shared>> {
    WINDOW_SESSION.try_with(|slot| slot.get().cloned()).ok().flatten()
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
        if let Some(cb) = self.on_stats_mode.lock().as_ref() {
            cb(mode);
        }
        // 让下一次重画不被“一秒内不重画”挡住
        self.stats_key.lock().1 = None;
        self.sync_overlays();
        self.request_overlay_refresh();
    }

    fn stats_hwnd(&self) -> HWND {
        self.stats_hwnd.load(Ordering::Relaxed) as HWND
    }

    fn is_streaming(&self) -> bool {
        matches!(*self.stage.lock(), SessionStage::Streaming)
    }

    fn set_stage(&self, stage: SessionStage) {
        let streaming = matches!(stage, SessionStage::Streaming);
        *self.stage.lock() = stage;
        if streaming && !self.handle_mode() {
            // 首帧出现后展示工具条，恢复期间暂停输入，避免用户操作看不到的桌面。
            *self.peek_until.lock() = Some(Instant::now() + Duration::from_millis(2500));
            self.set_toolbar_target(true);
        } else if !streaming {
            self.release_all();
            self.toolbar_visible.store(false, Ordering::Relaxed);
            self.toolbar_anim.lock().jump(false);
        }
        self.request_relative_mouse_sync();
        self.request_overlay_refresh();
    }

    fn send(&self, ev: InputEvent) {
        if matches!(ev, InputEvent::ReleaseAll) {
            // 远端会把鼠标键也全松开，之后本机真正松手时不用再发
            self.remote_buttons.store(0, Ordering::Relaxed);
        }
        if let Some(tx) = self.input_tx.lock().as_ref() {
            tx.send(ev);
        }
    }

    fn push_action(&self, action: UiAction) {
        self.actions.lock().push_back(action);
    }

    fn push_window_event(&self, ev: SessionWindowEvent) {
        self.window_events.lock().push_back(ev);
    }

    fn request_quit(&self) {
        self.push_action(UiAction::Quit);
        self.push_window_event(SessionWindowEvent::CancelOrClose);
    }

    fn release_all(&self) {
        self.keyboard.lock().on_kill_focus();
        self.send(InputEvent::ReleaseAll);
    }

    /// 弹出菜单，直到它关掉。菜单开着时按键不转发，松开的键远端收不到，所以先全部释放。
    fn with_menu<T>(&self, show: impl FnOnce() -> T) -> T {
        self.menu_open.store(true, Ordering::Relaxed);
        self.sync_relative_mouse();
        self.release_all();
        let choice = show();
        self.menu_open.store(false, Ordering::Relaxed);
        self.request_relative_mouse_sync();
        choice
    }

    fn select_monitor(&self, monitor_index: i32) {
        let should_switch = {
            let mut hud = self.hud.lock();
            let Some(hud) = hud.as_mut() else { return };
            if !hud.monitors.iter().any(|m| m.index as i32 == monitor_index) {
                return;
            }
            if effective_monitor_index(&hud.monitors, hud.active_monitor) == Some(monitor_index) {
                return;
            }
            hud.active_monitor = monitor_index;
            true
        };
        if !should_switch {
            return;
        }
        *self.pending_monitor.lock() = Some((monitor_index, Instant::now()));
        self.push_action(UiAction::SetMonitor(monitor_index));
        self.toolbar_key.lock().clear();
        self.render_toolbar();
    }

    fn cycle_monitor(&self) {
        let next = self
            .hud
            .lock()
            .as_ref()
            .and_then(|hud| next_monitor_index(&hud.monitors, hud.active_monitor));
        if let Some(idx) = next {
            self.select_monitor(idx);
        }
    }

    fn select_monitor_slot(&self, slot: usize) {
        let result = {
            let hud = self.hud.lock();
            let Some(hud) = hud.as_ref() else {
                self.show_toast(format!("远端没有屏 {slot}"), Duration::from_secs(2));
                return;
            };
            match nth_monitor_index(&hud.monitors, slot) {
                Some(idx) => Ok(idx),
                None => Err(hud.monitors.len()),
            }
        };
        match result {
            Ok(idx) => self.select_monitor(idx),
            Err(0) => self.show_toast(format!("远端没有屏 {slot}"), Duration::from_secs(2)),
            Err(count) => self.show_toast(format!("没有屏 {slot}（共 {count} 块屏）"), Duration::from_secs(2)),
        }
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
        let (px, py) = lparam_point(lparam);
        let (px, py) = (f64::from(px), f64::from(py));
        let fx = ((px - ox) / dw).clamp(0.0, 1.0);
        let fy = ((py - oy) / dh).clamp(0.0, 1.0);
        self.send(InputEvent::MouseMove {
            x: (fx * 65535.0).round() as u16,
            y: (fy * 65535.0).round() as u16,
        });
    }

    fn video_screen_rect(&self) -> Option<RECT> {
        let (ox, oy, dw, dh) = self.video_rect()?;
        let hwnd = self.hwnd();
        let mut tl = POINT { x: ox.round() as i32, y: oy.round() as i32 };
        let mut br = POINT { x: (ox + dw).round() as i32, y: (oy + dh).round() as i32 };
        unsafe {
            if ClientToScreen(hwnd, &mut tl) == 0 || ClientToScreen(hwnd, &mut br) == 0 {
                return None;
            }
        }
        (br.x > tl.x && br.y > tl.y).then_some(RECT { left: tl.x, top: tl.y, right: br.x, bottom: br.y })
    }

    fn request_relative_mouse_sync(&self) {
        let hwnd = self.hwnd();
        if !hwnd.is_null() {
            unsafe { PostMessageW(hwnd, WM_APP_RELATIVE_MOUSE, 0, 0) };
        }
    }

    fn unlock_relative_mouse(&self) {
        if !self.relative_mouse_locked.swap(false, Ordering::Relaxed) {
            return;
        }
        mouse_grab::release(self.hwnd());
        refresh_cursor(self);
    }

    /// 必须在窗口线程上调用：根据远端光标显隐、焦点与菜单状态切换相对鼠标锁定和 Raw Input。
    fn sync_relative_mouse(&self) {
        self.update_relative_mouse(false);
    }

    /// `pull_in`：光标不在画面里时也锁，把它带进画面（用户按快捷键要求锁定时用）。
    fn update_relative_mouse(&self, pull_in: bool) {
        let hwnd = self.hwnd();
        // 测试窗口是隐藏的，不会到前台
        let active_window = !hwnd.is_null()
            && (cfg!(test)
                || unsafe {
                    GetForegroundWindow() == hwnd && IsIconic(hwnd) == 0 && IsWindowVisible(hwnd) != 0
                });
        let override_mode = RelativeMouseOverride::from_u8(self.relative_mouse_override.load(Ordering::Relaxed));
        let want = should_lock_relative_mouse(
            self.host_relative_mouse.load(Ordering::Relaxed),
            self.is_streaming(),
            self.control.load(Ordering::Relaxed),
            active_window,
            self.menu_open.load(Ordering::Relaxed),
            self.in_size_move.load(Ordering::Relaxed),
            self.relative_mouse_rearm.load(Ordering::Relaxed),
            self.cursor_visible.load(Ordering::Relaxed),
            override_mode,
        );
        if !want {
            self.unlock_relative_mouse();
            return;
        }
        let Some(bounds) = self.video_screen_rect() else {
            self.unlock_relative_mouse();
            return;
        };
        let Some(pt) = mouse_grab::cursor_pos() else {
            self.unlock_relative_mouse();
            return;
        };
        let was_locked = self.relative_mouse_locked.load(Ordering::Relaxed);
        if !was_locked
            && !pull_in
            && override_mode == RelativeMouseOverride::Auto
            && !pt_in_rect(&bounds, pt.x, pt.y)
        {
            return;
        }
        let Some(clip) = clip_rect_at_cursor(pt, below_toolbar(bounds, self.toolbar_screen_bottom())) else {
            self.unlock_relative_mouse();
            return;
        };
        if let Err(err) = mouse_grab::grab(hwnd, &clip) {
            diag::warn!("win-client: cannot lock mouse: {err}");
            self.unlock_relative_mouse();
            return;
        }
        if !was_locked {
            self.relative_mouse_locked.store(true, Ordering::Relaxed);
            unsafe { SetCursor(null_mut()) };
            if !self.toolbar_pinned.load(Ordering::Relaxed) && self.toolbar_visible.load(Ordering::Relaxed) {
                self.set_toolbar_target(false);
                self.sync_overlays();
            }
        }
    }

    /// 工具条完全滑出时的下沿（屏幕坐标），小把手也在它以上。
    fn toolbar_screen_bottom(&self) -> i32 {
        let hwnd = self.hwnd();
        let mut pt = POINT { x: 0, y: caption_height(hwnd) };
        unsafe { ClientToScreen(hwnd, &mut pt) };
        pt.y + ((TOOLBAR_TOP_MARGIN + TOOLBAR_HEIGHT) as f32 * window_scale(hwnd)).ceil() as i32
    }

    /// 快捷键：锁定或解锁游戏鼠标。提示说的是实际结果。
    fn toggle_relative_mouse(&self) {
        let set_override = |mode: RelativeMouseOverride| {
            self.relative_mouse_override.store(mode.to_u8(), Ordering::Relaxed);
        };
        let msg = if self.relative_mouse_locked.load(Ordering::Relaxed) {
            set_override(RelativeMouseOverride::ForceOff);
            self.sync_relative_mouse();
            "已解锁鼠标".into()
        } else if !self.is_streaming() {
            return;
        } else if !self.control.load(Ordering::Relaxed) {
            "仅观看时不能锁定鼠标".into()
        } else if !self.host_relative_mouse.load(Ordering::Relaxed) {
            "被控端不支持相对鼠标模式".into()
        } else {
            self.relative_mouse_rearm.store(false, Ordering::Relaxed);
            // 远端光标已经隐藏时用自动：游戏打开菜单、重新显示光标时会自己解锁
            set_override(if self.cursor_visible.load(Ordering::Relaxed) {
                RelativeMouseOverride::ForceOn
            } else {
                RelativeMouseOverride::Auto
            });
            self.update_relative_mouse(true);
            if self.relative_mouse_locked.load(Ordering::Relaxed) {
                let prefix = ShortcutPrefix::from_u8(self.shortcut_prefix.load(Ordering::Relaxed));
                format!("已锁定游戏鼠标（按 {} + M 解锁）", prefix.platform_label())
            } else {
                set_override(RelativeMouseOverride::Auto);
                "没能锁定鼠标，请再试一次".into()
            }
        };
        self.show_toast(msg, Duration::from_secs(2));
    }

    fn set_control(&self, on: bool) {
        diag::log!("win-client: control {}", if on { "on" } else { "off" });
        self.control.store(on, Ordering::Relaxed);
        *self.view_cursor_position.lock() = None;
        if !on {
            self.relative_mouse_override.store(RelativeMouseOverride::Auto.to_u8(), Ordering::Relaxed);
            self.keyboard.lock().on_control_disabled();
            self.send(InputEvent::ReleaseAll);
        }
        self.push_action(UiAction::SetControl(on));
        self.request_relative_mouse_sync();
        refresh_cursor(self);
        self.request_overlay_refresh();
    }

    fn set_audio(&self, on: bool) {
        self.audio_enabled.store(on, Ordering::Relaxed);
        self.push_action(UiAction::SetAudio(on));
        self.request_overlay_refresh();
    }

    fn show_toast(&self, msg: String, duration: Duration) {
        let until = Instant::now() + duration;
        *self.toast.lock() = Some((msg, until));
        let mut peek = self.peek_until.lock();
        *peek = Some(peek.map_or(until, |prev| prev.max(until)));
        drop(peek);
        if self.is_streaming() {
            self.set_toolbar_target(true);
            self.toolbar_key.lock().clear();
            self.request_overlay_refresh();
        }
    }

    fn is_fullscreen(&self) -> bool {
        self.windowed.lock().is_some()
    }

    fn toggle_fullscreen(&self) {
        let hwnd = self.hwnd();
        let mut saved = self.windowed.lock();
        unsafe {
            match saved.take() {
                // 最大化时进的全屏：全屏期间系统记的还原大小变成了整个屏幕，只还原样式的话，
                // 之后再点“还原”窗口仍是满屏。连同最大化之前的大小一起重新摆一次
                Some((style, _, normal)) if style as u32 & WS_MAXIMIZE != 0 => {
                    SetWindowLongPtrW(hwnd, GWL_STYLE, style & !(WS_MAXIMIZE as isize));
                    SetWindowPos(hwnd, null_mut(), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
                    let mut placement: WINDOWPLACEMENT = std::mem::zeroed();
                    placement.length = size_of::<WINDOWPLACEMENT>() as u32;
                    placement.showCmd = SW_SHOWMAXIMIZED as u32;
                    placement.rcNormalPosition = normal;
                    SetWindowPlacement(hwnd, &placement);
                }
                Some((style, rc, _)) => {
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
                    // 最大化时进全屏，rc 是铺满屏幕的大小；记窗口大小要用最大化之前的
                    let mut placement: WINDOWPLACEMENT = std::mem::zeroed();
                    placement.length = size_of::<WINDOWPLACEMENT>() as u32;
                    let normal = if GetWindowPlacement(hwnd, &mut placement) == 0 { rc } else { placement.rcNormalPosition };
                    *saved = Some((style, rc, normal));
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
        self.request_relative_mouse_sync();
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
        self.toolbar_anim.lock().retarget(visible, Instant::now());
        // Only sync_overlays on the window thread may start/stop the timer.
    }

    fn toolbar_shown(&self) -> f32 {
        self.toolbar_anim.lock().shown(Instant::now())
    }

    fn handle_hwnd(&self) -> HWND {
        self.handle_hwnd.load(Ordering::Relaxed) as HWND
    }

    fn handle_mode(&self) -> bool {
        self.handle_mode.load(Ordering::Relaxed)
    }

    /// 工具条的水平位置：小把手模式下跟着把手，否则居中。
    fn toolbar_center(&self) -> f32 {
        if self.handle_mode() { *self.handle_center.lock() } else { 0.5 }
    }

    /// 摆好并重画小把手：小把手模式、在串流、工具条收着（或正在收回去）时显示。
    fn sync_handle(&self) {
        let visible = self.handle_mode() && self.is_streaming()
            && !self.toolbar_visible.load(Ordering::Relaxed) && self.toolbar_shown() <= 0.0;
        let center = *self.handle_center.lock();
        if let Some((w, h)) = place_handle(self.hwnd(), self.handle_hwnd(), center, caption_height(self.hwnd()), visible) {
            present_handle(self.handle_hwnd(), w, h, overlay_scale(self), self.handle_hover.load(Ordering::Relaxed));
        }
    }

    /// 点了把手：工具条在把手的位置滑出来（鼠标离开工具条一会儿后照常收回去）。
    fn open_toolbar_from_handle(&self) {
        *self.leave_since.lock() = None;
        // 把手随即藏起来，收不到鼠标离开的通知；下次出来时不该还是悬停的样子
        self.handle_hover.store(false, Ordering::Relaxed);
        self.toolbar_key.lock().clear();
        self.set_toolbar_target(true);
        self.sync_overlays();
    }

    /// 动画没走完就开逐帧定时器（10 ms 一帧，实际受系统定时器精度限制）。
    fn ensure_anim_timer(&self) {
        let hwnd = self.hwnd();
        if hwnd.is_null() || self.anim_timer.load(Ordering::Relaxed) {
            return;
        }
        if self.toolbar_anim.lock().settled(Instant::now()) {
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
            let mut quiet = self.suggest_quiet_until.lock();
            if quiet.is_some_and(|t| now < t) {
                return;
            }
            *quiet = Some(now + SUGGEST_QUIET);
        }
        let Some((lower, label)) = lower_profile(hud.active_profile) else {
            return;
        };
        let change = if lower.height != hud.active_profile.height {
            ProfileChange::height(lower.height)
        } else {
            ProfileChange::fps(lower.fps)
        };
        diag::log!("win-client: link cannot carry {}, suggesting {label}", hud.active_profile.display_label());
        *self.suggest.lock() = Some((change, label, now + SUGGEST_SHOW));
        // 工具条的显隐由窗口线程的定时器根据 peek_until 决定
        *self.peek_until.lock() = Some(now + SUGGEST_SHOW);
    }

    fn sync_overlays(&self) {
        self.sync_view_cursor();
        // 浮层是独立的弹出窗口，不应在主窗口尚未显示时弹出来。
        if unsafe { IsWindowVisible(self.hwnd()) } == 0 {
            return;
        }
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
        if let Some(renderer) = self.renderer.lock().as_ref() {
            renderer.request(job);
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
        let hud = self.hud.lock().clone();
        let hover = *self.toolbar_hover.lock();
        // 过期的提示由 OVERLAY_TIMER 清掉
        let toast = self.toast.lock().as_ref().map(|(text, _)| text.clone());
        let suggest = self.suggest.lock().as_ref().map(|(_, label, _)| label.clone());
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
            file_transfer: self.on_file_transfer.lock().is_some(),
        };
        let scale = overlay_scale(self);
        // 工具条上显示的东西没变（只是窗口挪了、统计数字变了）就不重画：
        // 重画费时，没必要做
        let key = format!(
            "{}x{}@{scale}|{}{}{}{}{}|{:?}|{:?}|{:?}|{}",
            rc.right,
            rc.bottom,
            info.control,
            info.audio_enabled,
            info.fullscreen,
            info.pinned,
            info.file_transfer,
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
        if *self.toolbar_key.lock() == key {
            return;
        }
        let began = Instant::now();
        if let Some((content, hits)) =
            render_content(rc.right, rc.bottom, scale, |hdc, logical| paint_toolbar(hdc, logical, &info))
        {
            *self.toolbar_hits.lock() = hits;
            *self.toolbar_key.lock() = key;
            // 几乎不透明的浅色底，不描边：圆角边缘只靠逐像素透明度抗锯齿，深色画面上不再有白边
            if let Some(frame) = compose(&content, scale, (TOOLBAR_HEIGHT / 2) as f32, (248, 250, 253), 0.94) {
                *self.toolbar_frame.lock() = Some(frame);
                self.post_present();
            }
        }
        let ms = began.elapsed().as_secs_f64() * 1000.0;
        if ms > 15.0 {
            diag::log!("win-client: toolbar repaint took {ms:.1} ms ({}x{})", rc.right, rc.bottom);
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
        let toolbar = self.toolbar_frame.lock().take();
        if let Some(frame) = toolbar {
            // 正在滑入滑出时按动画此刻的透明度贴，不然重画的那一帧会闪一下
            frame.apply(self.toolbar_hwnd(), toolbar_opacity(self.toolbar_shown()));
        }
        let stats = self.stats_frame.lock().take();
        if let Some(frame) = stats {
            frame.apply(self.stats_hwnd(), 255);
        }
    }

    /// 停掉后台绘制线程并等它退出（窗口线程上调用，销毁浮层窗口之前）。
    ///
    /// 绘制线程只读窗口大小、合成位图、`PostMessage`，从不同步等窗口线程，所以这里等它不会死锁。
    fn stop_overlay_renderer(&self) {
        let renderer = self.renderer.lock().take();
        drop(renderer);
        self.toolbar_frame.lock().take();
        self.stats_frame.lock().take();
    }

    /// 重画状态角标：底板几乎全透明（90% 透明），字是实的。在后台绘制线程上执行。
    fn render_stats_now(&self) {
        let st = self.stats_hwnd();
        if st.is_null() {
            return;
        }
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(st, &mut rc) };
        let hud = self.hud.lock().clone();
        let mode = self.stats_mode();
        if mode == StatsMode::Hidden {
            return;
        }
        let scale = overlay_scale(self);
        // 数字每秒更新一次就够了；尺寸没变时，窗口挪动、统计数据到来都不在一秒内重画。
        // 重画在窗口线程上做，太频繁会让视频子窗口跟着卡。
        let key = format!("{}x{}@{scale}|{mode:?}|{}", rc.right, rc.bottom, hud.is_some());
        {
            let last = self.stats_key.lock();
            if last.0 == key && last.1.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                return;
            }
        }
        let began = Instant::now();
        if let Some((content, ())) =
            render_content(rc.right, rc.bottom, scale, |hdc, logical| paint_stats_badge(hdc, logical, hud.as_ref(), mode))
            // 80% 透明的黑底
            && let Some(frame) = compose(&content, scale, 12.0, (0, 0, 0), 0.2)
        {
            *self.stats_frame.lock() = Some(frame);
            *self.stats_key.lock() = (key, Some(Instant::now()));
            self.post_present();
        }
        let ms = began.elapsed().as_secs_f64() * 1000.0;
        if ms > 15.0 {
            diag::log!("win-client: status badge repaint took {ms:.1} ms ({}x{})", rc.right, rc.bottom);
        }
    }

    fn rebuild_cursor(&self) {
        let new_cursor = {
            let src = self.cursor_src.lock();
            let system = src.as_ref().and_then(|(shape, _)| shape.system);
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
        // WM_APP_CURSOR runs on the window thread. Replace any selected
        // cursor synchronously before freeing the previous owned bitmap.
        unsafe {
            if old != 0 && GetCursor() == old as HCURSOR {
                SetCursor(LoadCursorW(null_mut(), IDC_ARROW));
            }
            let mut pt = std::mem::zeroed();
            if GetCursorPos(&mut pt) != 0 && WindowFromPoint(pt) == self.hwnd() {
                SendMessageW(self.hwnd(), WM_SETCURSOR, self.hwnd() as WPARAM, HTCLIENT as LPARAM);
            }
            if old != 0 { DestroyIcon(old as HICON); }
        }
    }
}

mod mouse_grab;
mod overlay_worker;
mod view_cursor;
use overlay_worker::{OverlayWorker, RenderJob};

fn overlay_scale(shared: &Shared) -> f32 {
    window_scale(shared.hwnd())
}

/// 鼠标消息的 lparam 里带的坐标。
fn lparam_point(lparam: LPARAM) -> (i32, i32) {
    (i32::from((lparam & 0xFFFF) as u16 as i16), i32::from(((lparam >> 16) & 0xFFFF) as u16 as i16))
}

/// 鼠标离开 `hwnd` 时发 `WM_MOUSELEAVE`。
fn track_mouse_leave(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe { TrackMouseEvent(&mut tme) };
}

/// 浮层窗口收到的鼠标坐标（物理像素）换算成绘制用的逻辑像素。
fn overlay_point(shared: &Shared, lparam: LPARAM) -> (i32, i32) {
    let scale = overlay_scale(shared);
    let (x, y) = lparam_point(lparam);
    ((x as f32 / scale) as i32, (y as f32 / scale) as i32)
}

/// 客户区坐标（来自鼠标消息的 lparam）是否落在自绘标题栏上。按住鼠标拖动画面时不算（那是在操作远端）。
fn in_caption(hwnd: HWND, lparam: LPARAM) -> bool {
    let (_, y) = lparam_point(lparam);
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

fn cursor_size(shape: &CursorShape, scale: f64) -> (usize, usize) {
    let limit = usize::from(stream_proto::cursor::MAX_CURSOR_SIZE);
    let scaled = |side: u16| ((f64::from(side) * scale).round() as usize).clamp(1, limit);
    (scaled(shape.width), scaled(shape.height))
}

/// 本机鼠标和观看浮层共用同一套按透明度加权的双线性缩放。
fn cursor_bitmap(shape: &CursorShape, dw: usize, dh: usize) -> Vec<u8> {
    let (sw, sh) = (usize::from(shape.width), usize::from(shape.height));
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
    bgra
}

fn make_cursor(shape: &CursorShape, scale: f64) -> usize {
    let (dw, dh) = cursor_size(shape, scale);
    let bgra = cursor_bitmap(shape, dw, dh);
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
    let hit_at = |lparam| {
        let (x, y) = overlay_point(&shared, lparam);
        shared.toolbar_hits.lock().iter().find(|h| pt_in_rect(&h.rect, x, y)).cloned()
    };
    match msg {
        WM_MOUSEMOVE => {
            let hit = hit_at(lparam).map(|h| h.kind);
            let mut hov = shared.toolbar_hover.lock();
            if *hov != hit {
                *hov = hit;
                drop(hov);
                shared.render_toolbar();
            }
            return 0;
        }
        WM_LBUTTONUP => {
            if let Some(hit) = hit_at(lparam) {
                // 弹出菜单的位置：按钮左下角
                let menu_anchor = || {
                    let k = overlay_scale(&shared);
                    let mut pt = POINT { x: (hit.rect.left as f32 * k) as i32, y: (hit.rect.bottom as f32 * k) as i32 };
                    unsafe { ClientToScreen(hwnd, &mut pt) };
                    pt
                };
                match hit.kind {
                    ToolbarItemKind::Monitor(idx) => {
                        shared.select_monitor(idx);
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
                        let pt = menu_anchor();
                        let hud = shared.hud.lock().clone();
                        let decoder = *shared.decoder_device.lock();
                        let choice = shared.with_menu(|| show_quality_menu(shared.hwnd(), pt, hud.as_ref(), decoder));
                        match choice {
                            Some(QualityChoice::Action(act)) => shared.push_action(act),
                            // 解码管线在下一帧到来时按新显卡重建（等关键帧）
                            Some(QualityChoice::Decoder(device)) => *shared.decoder_device.lock() = device,
                            None => {}
                        }
                    }
                    ToolbarItemKind::Stats => {
                        let pt = menu_anchor();
                        let choice = shared.with_menu(|| show_stats_menu(shared.hwnd(), pt, shared.stats_mode()));
                        if let Some(mode) = choice {
                            diag::log!("win-client: stats badge {mode:?}");
                            shared.set_stats_mode(mode);
                        }
                    }
                    ToolbarItemKind::SpecialKeys => {
                        let pt = menu_anchor();
                        let events = shared.with_menu(|| show_special_keys_menu(shared.hwnd(), pt));
                        for ev in events {
                            shared.send(ev);
                        }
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
                        let picked = shared.suggest.lock().take();
                        if let Some((change, label, _)) = picked {
                            diag::log!("win-client: lowering to {label} as suggested");
                            shared.push_action(UiAction::ChangeProfile(change));
                        }
                        *shared.peek_until.lock() = None;
                        shared.render_toolbar();
                    }
                    ToolbarItemKind::FileTransfer => {
                        if let Some(cb) = shared.on_file_transfer.lock().as_ref() {
                            cb();
                        }
                    }
                    ToolbarItemKind::Disconnect => {
                        shared.request_quit();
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
            *shared.handle_drag.lock() =
                Some(HandleDrag { start_x: pt.x, grab_dx: pt.x - (rc.left + rc.right) / 2, moved: false });
            return 0;
        }
        WM_MOUSEMOVE => {
            if !shared.handle_hover.swap(true, Ordering::Relaxed) {
                track_mouse_leave(hwnd);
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
                let mut drag = shared.handle_drag.lock();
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
                handle_drag_center(cw, hw, pt.x - tl.x, d.grab_dx)
            };
            *shared.handle_center.lock() = center;
            // Dragging changes position only. Reuse the layered bitmap.
            place_handle(main, hwnd, center, caption_height(main), true);
            return 0;
        }
        WM_LBUTTONUP => {
            let drag = shared.handle_drag.lock().take();
            unsafe { ReleaseCapture() };
            match drag {
                Some(d) if d.moved => {
                    let center = *shared.handle_center.lock();
                    diag::log!("win-client: toolbar handle moved to {center:.3}");
                    if let Some(cb) = shared.on_handle_moved.lock().as_ref() {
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
            let drag = shared.handle_drag.lock().take();
            if drag.is_some_and(|d| d.moved)
                && let Some(cb) = shared.on_handle_moved.lock().as_ref()
            {
                cb(*shared.handle_center.lock());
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

fn no_mouse_buttons(flags: usize) -> bool {
    // MK_LBUTTON | MK_RBUTTON | MK_MBUTTON | MK_XBUTTON1 | MK_XBUTTON2
    flags & 0x73 == 0
}

/// 鼠标消息落在进度页的哪个按钮上。按钮位置是逻辑像素、相对标题栏下沿。
fn main_button_at(shared: &Shared, hwnd: HWND, lparam: LPARAM) -> Option<MainButtonKind> {
    let k = window_scale(hwnd);
    let (px, py) = lparam_point(lparam);
    let x = (px as f32 / k) as i32;
    let y = ((py - caption_height(hwnd)) as f32 / k) as i32;
    shared.main_hits.lock().iter().find(|h| pt_in_rect(&h.rect, x, y)).map(|h| h.kind)
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(shared) = current() else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    let streaming = shared.is_streaming();
    let control = streaming && shared.control.load(Ordering::Relaxed);
    // 按着鼠标时控制可能被关掉、画面可能中断，松开时不管还在不在控制都要放开捕获，
    // 否则鼠标消息一直归主窗口，工具条和标题栏按钮点不动。
    let release_capture = || unsafe {
        if no_mouse_buttons(wparam) && GetCapture() == hwnd {
            ReleaseCapture();
        }
    };
    let button = |button: MouseButton, down: bool| {
        let bit = 1u8 << button as u8;
        if down {
            if !control {
                return;
            }
            if shared.relative_mouse_rearm.swap(false, Ordering::Relaxed)
                || !shared.relative_mouse_locked.load(Ordering::Relaxed)
            {
                shared.sync_relative_mouse();
            }
            unsafe { SetCapture(hwnd) };
            shared.remote_buttons.fetch_or(bit, Ordering::Relaxed);
        } else {
            release_capture();
            // 在标题栏按钮、工具条或别的窗口上按下、拖到画面里才松手的，远端没收到过按下，也就不发松开
            let held = shared.remote_buttons.fetch_and(!bit, Ordering::Relaxed) & bit != 0;
            if !control || !held {
                return;
            }
        }
        if !shared.relative_mouse_locked.load(Ordering::Relaxed) {
            shared.send_mouse_move(lparam);
        }
        shared.send(InputEvent::MouseButton { button, down });
    };
    // 鼠标离开标题栏按钮进到画面里：取消按钮的悬停高亮
    if msg == WM_MOUSEMOVE && !in_caption(hwnd, lparam) && shared.caption_hover.lock().take().is_some() {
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
            let (x, y) = lparam_point(lparam);
            let mut pt = POINT { x, y };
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
        // 其余按键也在这里吞掉，不能让标题栏按钮上的右键、中键传给远端
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_RBUTTONUP
        | WM_RBUTTONDBLCLK | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MBUTTONDBLCLK | WM_XBUTTONDOWN | WM_XBUTTONUP
        | WM_XBUTTONDBLCLK
            if in_caption(hwnd, lparam) =>
        {
            let (x, y) = lparam_point(lparam);
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe { GetClientRect(hwnd, &mut rc) };
            let hit = caption_buttons(rc.right, caption_height(hwnd), window_scale(hwnd))
                .into_iter()
                .find(|(_, r)| pt_in_rect(r, x, y))
                .map(|(kind, _)| kind);
            match msg {
                WM_MOUSEMOVE => {
                    let mut hover = shared.caption_hover.lock();
                    if *hover != hit {
                        *hover = hit;
                        drop(hover);
                        shared.invalidate_caption();
                        // 鼠标直接移出窗口时也要收到通知，好取消高亮
                        track_mouse_leave(hwnd);
                    }
                }
                WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => *shared.caption_pressed.lock() = hit,
                // 按下和松开在同一个按钮上才算点击，在画面里按下拖过来松手不能关掉会话
                WM_LBUTTONUP => match hit.filter(|_| shared.caption_pressed.lock().take() == hit) {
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
            // 之后在别的窗口里松手，这边收不到
            *shared.caption_pressed.lock() = None;
            if shared.caption_hover.lock().take().is_some() {
                shared.invalidate_caption();
            }
            return 0;
        }
        WM_SETCURSOR if (lparam & 0xFFFF) as u32 == HTCLIENT && cursor_in_caption(hwnd) => {
            unsafe { SetCursor(LoadCursorW(null_mut(), IDC_ARROW)) };
            return 1;
        }
        WM_CLOSE => {
            shared.request_quit();
            return 0;
        }
        WM_APP_ACTIVATE => {
            unsafe {
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                SetForegroundWindow(hwnd);
            }
            return 0;
        }
        WM_APP_QUIT => {
            shared.unlock_relative_mouse();
            *shared.closed_size.lock() = unsafe { normal_logical_size(hwnd, &shared) };
            // 先停掉后台绘制线程（关通道并等它退出），再销毁它会用到的浮层窗口
            shared.stop_overlay_renderer();
            // 浮层归主窗口所有，随它一起销毁。先清掉句柄，销毁过程中不再去摆它们。
            for overlay in [&shared.toolbar_hwnd, &shared.stats_hwnd, &shared.handle_hwnd, &shared.view_cursor_hwnd] {
                overlay.store(0, Ordering::Relaxed);
            }
            unsafe { DestroyWindow(hwnd) };
            return 0;
        }
        WM_DESTROY => {
            shared.unlock_relative_mouse();
            shared.hwnd.store(0, Ordering::Relaxed);
            shared.view_cursor_hwnd.store(0, Ordering::Relaxed);
            *shared.view_cursor_frame.lock() = None;
            let old = shared.hcursor.swap(0, Ordering::Relaxed);
            unsafe {
                if old != 0 {
                    if GetCursor() == old as HCURSOR { SetCursor(LoadCursorW(null_mut(), IDC_ARROW)); }
                    DestroyIcon(old as HICON);
                }
                PostQuitMessage(0);
            }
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
                let sub = if streaming { shared.caption_sub.lock().clone() } else { String::new() };
                let hover = *shared.caption_hover.lock();
                let maximized = unsafe { IsZoomed(hwnd) } != 0;
                paint_caption(hdc, rc.right, cap, window_scale(hwnd), &shared.device_name, &sub, maximized, hover);
            }
            // 串流时标题栏以下是视频子窗口，不用画
            if !streaming {
                rc.top += cap;
                let stage = shared.stage.lock().clone();
                let hover = *shared.main_hover.lock();
                let copied = shared
                    .copied_until
                    .lock()
                    .is_some_and(|u| Instant::now() < u);
                let hits = paint_stage_screen(hdc, rc, window_scale(hwnd), &shared.device_name, &stage, hover, copied);
                *shared.main_hits.lock() = hits;
            }
            unsafe { EndPaint(hwnd, &ps) };
            return 0;
        }
        WM_TIMER if wparam == ANIM_TIMER => {
            let now = Instant::now();
            let (shown, settled) = {
                let anim = shared.toolbar_anim.lock();
                (anim.shown(now), anim.settled(now))
            };
            if streaming {
                place_toolbar(hwnd, shared.toolbar_hwnd(), shown, shared.toolbar_center(), caption_height(hwnd));
            }
            if settled {
                unsafe { KillTimer(hwnd, ANIM_TIMER) };
                shared.anim_timer.store(false, Ordering::Relaxed);
                shared.sync_handle();
            }
            return 0;
        }
        WM_TIMER if wparam == OVERLAY_TIMER => {
            if streaming {
                let now = Instant::now();
                let mut notice_expired = false;
                {
                    let mut toast = shared.toast.lock();
                    if toast.as_ref().is_some_and(|(_, until)| now >= *until) {
                        *toast = None;
                        notice_expired = true;
                    }
                }
                {
                    let mut suggest = shared.suggest.lock();
                    if suggest.as_ref().is_some_and(|(_, _, until)| now >= *until) {
                        *suggest = None;
                        notice_expired = true;
                    }
                }
                let pinned = shared.toolbar_pinned.load(Ordering::Relaxed);
                let menu_open = shared.menu_open.load(Ordering::Relaxed);
                let cur_vis = shared.toolbar_visible.load(Ordering::Relaxed);
                let (handle_mode, center) = (shared.handle_mode(), shared.toolbar_center());
                let mut peek = shared.peek_until.lock();
                let mut leave = shared.leave_since.lock();
                let mut enter = shared.enter_since.lock();
                let next_vis = if shared.relative_mouse_locked.load(Ordering::Relaxed) {
                    *enter = None;
                    pinned || menu_open || peek.is_some_and(|u| now < u)
                } else {
                    update_toolbar_auto_visibility(
                        hwnd, pinned, menu_open, handle_mode, center, &mut peek, &mut leave, &mut enter, cur_vis,
                    )
                };
                drop(peek);
                drop(leave);
                drop(enter);
                if next_vis != cur_vis {
                    shared.set_toolbar_target(next_vis);
                    if next_vis {
                        // 工具条每次出现都重画一次，别指望隐藏前贴上去的图还在
                        shared.toolbar_key.lock().clear();
                    }
                    shared.sync_overlays();
                } else if notice_expired && cur_vis {
                    shared.toolbar_key.lock().clear();
                    shared.render_toolbar();
                }
            } else {
                // 检查“已复制”提示是否过期
                let expired = {
                    let mut c = shared.copied_until.lock();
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
        WM_WINDOWPOSCHANGED => {
            if shared.relative_mouse_locked.load(Ordering::Relaxed) {
                shared.sync_relative_mouse();
            }
            shared.sync_overlays();
        }
        WM_SIZE => {
            if shared.relative_mouse_locked.load(Ordering::Relaxed) {
                shared.sync_relative_mouse();
            }
            unsafe { PostMessageW(hwnd, WM_APP_CURSOR, 0, 0) };
        }
        WM_APP_HOTKEY => {
            match wparam {
                HOTKEY_CONTROL => shared.set_control(!shared.control.load(Ordering::Relaxed)),
                HOTKEY_FULLSCREEN => shared.toggle_fullscreen(),
                HOTKEY_RELATIVE_MOUSE => shared.toggle_relative_mouse(),
                HOTKEY_QUIT => {
                    shared.request_quit();
                }
                HOTKEY_CYCLE_MONITOR => shared.cycle_monitor(),
                HOTKEY_MONITOR_1 => shared.select_monitor_slot(1),
                HOTKEY_MONITOR_2 => shared.select_monitor_slot(2),
                HOTKEY_MONITOR_3 => shared.select_monitor_slot(3),
                HOTKEY_MONITOR_4 => shared.select_monitor_slot(4),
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
            *shared.view_cursor_frame.lock() = None;
            shared.sync_view_cursor();
            return 0;
        }
        WM_APP_CURSOR_POSITION => {
            shared.sync_view_cursor();
            return 0;
        }
        WM_APP_RELATIVE_MOUSE => {
            shared.sync_relative_mouse();
            return 0;
        }
        WM_APP_TITLE => {
            let title = wide(&shared.title.lock());
            unsafe { SetWindowTextW(hwnd, title.as_ptr()) };
            shared.invalidate_caption();
            return 0;
        }
        WM_SETCURSOR if (lparam & 0xFFFF) as u32 == HTCLIENT => {
            if shared.relative_mouse_locked.load(Ordering::Relaxed) {
                unsafe { SetCursor(null_mut()) };
                return 1;
            }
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
        WM_SETFOCUS => {
            // 恢复画面期间切回来也要通知远端，剪贴板不依赖视频
            if let Some(ctrl) = shared.clipboard_ctrl.lock().as_ref() {
                ctrl.on_focus_gained();
            }
        }
        WM_ACTIVATE => {
            if (wparam & 0xFFFF) as u32 == WA_INACTIVE {
                shared.relative_mouse_rearm.store(true, Ordering::Relaxed);
                shared.unlock_relative_mouse();
            }
        }
        WM_ENTERSIZEMOVE => {
            shared.in_size_move.store(true, Ordering::Relaxed);
            shared.relative_mouse_rearm.store(true, Ordering::Relaxed);
            shared.unlock_relative_mouse();
        }
        WM_EXITSIZEMOVE => {
            shared.in_size_move.store(false, Ordering::Relaxed);
            shared.sync_relative_mouse();
        }
        WM_CANCELMODE => {
            shared.unlock_relative_mouse();
        }
        WM_KILLFOCUS => {
            shared.relative_mouse_rearm.store(true, Ordering::Relaxed);
            shared.unlock_relative_mouse();
            // 弹出菜单不会让会话窗口失焦；菜单开着时收到这条就是真的切走了
            if let Some(ctrl) = shared.clipboard_ctrl.lock().as_ref() {
                ctrl.on_focus_lost();
            }
            *shared.caption_pressed.lock() = None;
            let had_remote = shared.keyboard.lock().on_kill_focus();
            if control || had_remote {
                shared.send(InputEvent::ReleaseAll);
            }
        }
        WM_INPUT => {
            if control && shared.relative_mouse_locked.load(Ordering::Relaxed) {
                let mut raw = RAWINPUT::default();
                let mut size = size_of::<RAWINPUT>() as u32;
                let got = unsafe {
                    GetRawInputData(
                        lparam as HRAWINPUT,
                        RID_INPUT,
                        (&raw mut raw).cast(),
                        &mut size,
                        size_of::<RAWINPUTHEADER>() as u32,
                    )
                };
                if got != u32::MAX && raw.header.dwType == RIM_TYPEMOUSE {
                    let mouse = unsafe { raw.data.mouse };
                    if mouse.usFlags & MOUSE_MOVE_ABSOLUTE == 0 {
                        let dx = mouse.lLastX.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                        let dy = mouse.lLastY.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                        if dx != 0 || dy != 0 {
                            shared.send(InputEvent::MouseMoveRel { dx, dy });
                        }
                    }
                }
            }
        }
        WM_MOUSEMOVE => {
            if !streaming {
                let hit = main_button_at(&shared, hwnd, lparam);
                let mut hov = shared.main_hover.lock();
                if *hov != hit {
                    *hov = hit;
                    drop(hov);
                    unsafe { InvalidateRect(hwnd, null(), 0) };
                }
                return 0;
            }
            if control {
                if shared.relative_mouse_locked.load(Ordering::Relaxed) {
                    return 0;
                }
                if !shared.cursor_visible.load(Ordering::Relaxed)
                    && !shared.relative_mouse_rearm.load(Ordering::Relaxed)
                {
                    shared.sync_relative_mouse();
                    if shared.relative_mouse_locked.load(Ordering::Relaxed) {
                        return 0;
                    }
                }
                shared.send_mouse_move(lparam);
            }
            return 0;
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            *shared.caption_pressed.lock() = None;
            // 串流时按下的记成没有，画面中断后松手不会点到进度页的按钮
            *shared.main_pressed.lock() = if streaming { None } else { main_button_at(&shared, hwnd, lparam) };
            if streaming {
                button(MouseButton::Left, true);
            }
            return 0;
        }
        WM_LBUTTONUP => {
            *shared.caption_pressed.lock() = None;
            if !streaming {
                release_capture();
                let pressed = shared.main_pressed.lock().take();
                if let Some(kind) = pressed.filter(|_| pressed == main_button_at(&shared, hwnd, lparam)) {
                    match kind {
                        MainButtonKind::Cancel => {
                            // 等首帧和恢复画面时会话仍在运行，单发窗口事件不能中断串流。
                            shared.request_quit();
                        }
                        MainButtonKind::Retry => {
                            shared.push_window_event(SessionWindowEvent::Retry);
                        }
                        MainButtonKind::OpenDiagnostics => {
                            shared.push_window_event(SessionWindowEvent::OpenDiagnostics);
                        }
                        MainButtonKind::CopyDiagnostics => {
                            let text = match &*shared.stage.lock() {
                                SessionStage::Failed { reason, diagnostics } => {
                                    format!("{reason}\n\n{diagnostics}")
                                }
                                _ => String::new(),
                            };
                            if !text.is_empty() && copy_text_to_clipboard(hwnd, &text) {
                                *shared.copied_until.lock() =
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
        WM_RBUTTONDOWN | WM_RBUTTONDBLCLK | WM_RBUTTONUP => {
            button(MouseButton::Right, msg != WM_RBUTTONUP);
            return 0;
        }
        WM_MBUTTONDOWN | WM_MBUTTONDBLCLK | WM_MBUTTONUP => {
            button(MouseButton::Middle, msg != WM_MBUTTONUP);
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

// 所有会话共用一个低级键盘钩子，每次按键只查前台窗口。最后一个窗口退出时才卸载。
struct KeyboardHook {
    tid: u32,
    thread: JoinHandle<()>,
    windows: HashMap<usize, Weak<Shared>>,
}

static KEYBOARD: Mutex<Option<KeyboardHook>> = Mutex::new(None);

fn register_keyboard(shared: &Arc<Shared>) {
    let mut slot = KEYBOARD.lock();
    if slot.is_none() {
        let Some((tid, thread)) = spawn_keyboard_hook() else { return };
        *slot = Some(KeyboardHook { tid, thread, windows: HashMap::new() });
    }
    if let Some(hook) = slot.as_mut() {
        hook.windows.insert(shared.hwnd() as usize, Arc::downgrade(shared));
    }
}

fn unregister_keyboard(hwnd: HWND, shared: &Arc<Shared>) {
    let mut slot = KEYBOARD.lock();
    let Some(hook) = slot.as_mut() else { return };
    // 销毁到消息循环退出之间，系统可能已把同一个 HWND 分给新窗口。
    if let Some(window) = hook.windows.get(&(hwnd as usize))
        && window.as_ptr() == Arc::as_ptr(shared)
    {
        hook.windows.remove(&(hwnd as usize));
    }
    if hook.windows.is_empty() {
        let hook = slot.take().unwrap();
        drop(slot); // 钩子可能也在查表，不能拿着锁等它退出
        unsafe { PostThreadMessageW(hook.tid, WM_QUIT, 0, 0) };
        let _ = hook.thread.join();
    }
}

fn keyboard_target(hwnd: HWND) -> Option<Arc<Shared>> {
    KEYBOARD.lock().as_ref()?.windows.get(&(hwnd as usize))?.upgrade()
}

/// 低级键盘钩子：窗口在前台且处于串流状态时拦截按键并转发给主机。
unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let pass = || unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) };
    if code != HC_ACTION as i32 {
        return pass();
    }
    let Some(shared) = keyboard_target(unsafe { GetForegroundWindow() }) else {
        return pass();
    };
    let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
    let down = info.flags & LLKHF_UP == 0;
    let scan = info.scanCode as u16;
    let extended = info.flags & LLKHF_EXTENDED != 0 && scan != 0x36;
    let Some(&hid) = shared.scan_to_hid.get(&(scan, extended)) else {
        return pass();
    };

    // 和切走、开菜单、停止串流时的释放串行，避免释放完又补发一次按下。
    let mut keyboard = shared.keyboard.lock();
    let hwnd = shared.hwnd();
    if hwnd.is_null()
        || unsafe { GetForegroundWindow() } != hwnd
        || !shared.is_streaming()
        || shared.menu_open.load(Ordering::Relaxed)
    {
        drop(keyboard);
        return pass();
    }
    let control = shared.control.load(Ordering::Relaxed);
    let prefix = ShortcutPrefix::from_u8(shared.shortcut_prefix.load(Ordering::Relaxed));
    let suppress_repeat = shared.relative_mouse_locked.load(Ordering::Relaxed);
    let outcome = keyboard.handle_key(hid, down, control, prefix, suppress_repeat);
    if outcome.release_remote {
        shared.send(InputEvent::ReleaseAll);
    }
    match outcome.action {
        KeyAction::PassLocal => {
            drop(keyboard);
            pass()
        }
        KeyAction::Swallow(Some(which)) => {
            drop(keyboard);
            // 钩子在单独的线程里，动窗口的事交给界面线程做，钩子本身不能等
            unsafe { PostMessageW(hwnd, WM_APP_HOTKEY, which, 0) };
            1
        }
        KeyAction::Swallow(None) => {
            drop(keyboard);
            1
        }
        KeyAction::ForwardRemote => {
            shared.send(InputEvent::Key { hid, down });
            1
        }
    }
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
            // 通知窗口线程可以用 PostThreadMessageW 退出前，先确保消息队列已创建。
            let mut msg: MSG = std::mem::zeroed();
            PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
            let hinstance = GetModuleHandleW(null());
            // 测试只驱动隐藏窗口的消息循环，不拦截本机键盘。
            let hook = if cfg!(test) { null_mut() } else {
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), hinstance, 0)
            };
            if hook.is_null() && !cfg!(test) {
                diag::warn!("win-client: keyboard hook install failed, keys will not be forwarded to host");
                let _ = tx.send(None);
                return;
            }
            let _ = tx.send(Some(windows_sys::Win32::System::Threading::GetCurrentThreadId()));
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if !hook.is_null() {
                UnhookWindowsHookEx(hook);
            }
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
    unsafe {
        let rc = if let Some((_, _, normal)) = *shared.windowed.lock() {
            normal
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
    WINDOW_SESSION.with(|slot| {
        let _ = slot.set(shared.clone());
    });
    unsafe {
        let hinstance = GetModuleHandleW(null());
        let main_cls = wide("GgycClientWindow");
        let vh_cls = wide("GgycVideoHost");
        let tb_cls = wide("GgycToolbarOverlay");
        let st_cls = wide("GgycStatsOverlay");
        let hd_cls = wide("GgycToolbarHandle");
        let cursor_cls = wide("GgycViewCursor");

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

        // 窗口类属于整个进程。不能在一个会话结束时注销，其他线程可能正在建窗。
        static CLASSES: std::sync::Once = std::sync::Once::new();
        CLASSES.call_once(|| {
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
            for (name, proc) in [
                (&tb_cls, toolbar_proc as _),
                (&hd_cls, handle_proc as _),
                (&st_cls, DefWindowProcW as _),
                (&cursor_cls, DefWindowProcW as _),
            ] {
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(proc),
                    hInstance: hinstance,
                    hCursor: LoadCursorW(null_mut(), IDC_HAND),
                    lpszClassName: name.as_ptr(),
                    ..std::mem::zeroed()
                });
            }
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
        // 让 WM_NCCALCSIZE 立即生效：系统标题栏换成自绘的。
        // 此时窗口还没显示，不带 SWP_NOACTIVATE 的话隐藏窗口也会被激活、抢走焦点。
        SetWindowPos(
            hwnd,
            null_mut(),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
        if let Some(size) = initial_size {
            place_centered(hwnd, size);
        }

        // 放视频的子窗口：禁用状态，鼠标消息直接落到主窗口（主窗口负责转发给远端），
        // 播放组件在它里面建的窗口也一样收不到。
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

        // 放在工具条和状态角标下面，不抢焦点、不参与鼠标命中测试。
        let cursor_hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            cursor_cls.as_ptr(),
            null(),
            WS_POPUP | WS_DISABLED,
            0, 0, 1, 1,
            hwnd,
            null_mut(),
            hinstance,
            null(),
        );
        shared.view_cursor_hwnd.store(cursor_hwnd as usize, Ordering::Relaxed);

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

        let target = Arc::downgrade(&shared);
        *shared.renderer.lock() = OverlayWorker::start(move |job| {
            let Some(target) = target.upgrade() else { return };
            match job {
                RenderJob::Toolbar => target.render_toolbar_now(),
                RenderJob::Stats => target.render_stats_now(),
            }
        }).map_err(|err| diag::warn!("win-client: cannot start overlay render thread: {err}")).ok();
        register_keyboard(&shared);
        SetTimer(hwnd, OVERLAY_TIMER, 60, None);
        // 单元测试也走真实的窗口过程，保持隐藏以免抢走用户焦点。
        if !cfg!(test) {
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
        }
        shared.sync_overlays();
        let _ = ready.send(Ok(()));

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        unregister_keyboard(hwnd, &shared);
        // 正常情况下 WM_APP_QUIT 已经停掉了后台绘制线程；窗口被别的方式销毁时在这里补上
        shared.stop_overlay_renderer();
    }
}

/// 可复用的 Windows 会话窗口句柄：先以连接进度页打开，连上后挂载 [`WinVideoSink`]，
/// 断线或失败时在同一个窗口内展示重连/失败诊断页。
pub struct WinSessionHandle {
    shared: Arc<Shared>,
    // 只在关闭时取一次线程句柄。向窗口投递消息无需等待解码管线初始化或拆除。
    ui: Mutex<Option<JoinHandle<()>>>,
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
            caption_pressed: Mutex::new(None),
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
            clipboard_ctrl: Mutex::new(None),
            decoder_device: Mutex::new(None),
            toolbar_pinned: AtomicBool::new(false),
            toolbar_visible: AtomicBool::new(false),
            toolbar_anim: Mutex::new(ToolbarAnim::new()),
            anim_timer: AtomicBool::new(false),
            suggest: Mutex::new(None),
            suggest_quiet_until: Mutex::new(None),
            was_limited: AtomicBool::new(false),
            // 状态角标默认展开，显示全部统计
            stats_mode: AtomicU8::new(LAST_STATS_MODE.load(Ordering::Relaxed)),
            on_stats_mode: Mutex::new(None),
            on_file_transfer: Mutex::new(None),
            menu_open: AtomicBool::new(false),
            video_w: AtomicU32::new(0),
            video_h: AtomicU32::new(0),
            cursor_src: Mutex::new(None),
            hcursor: AtomicUsize::new(0),
            system_cursor: AtomicUsize::new(0),
            cursor_visible: AtomicBool::new(true),
            host_relative_mouse: AtomicBool::new(false),
            relative_mouse_locked: AtomicBool::new(false),
            relative_mouse_override: AtomicU8::new(RelativeMouseOverride::Auto.to_u8()),
            relative_mouse_rearm: AtomicBool::new(false),
            in_size_move: AtomicBool::new(false),
            view_cursor_hwnd: AtomicUsize::new(0),
            view_cursor_position: Mutex::new(None),
            view_cursor_frame: Mutex::new(None),
            title: Mutex::new(title.clone()),
            keyboard: Mutex::new(KeyboardState::default()),
            shortcut_prefix: AtomicU8::new(ShortcutPrefix::default().to_u8()),
            pending_monitor: Mutex::new(None),
            windowed: Mutex::new(None),
            remote_buttons: AtomicU8::new(0),
            scan_to_hid,
            main_hits: Mutex::new(Vec::new()),
            main_hover: Mutex::new(None),
            main_pressed: Mutex::new(None),
            toolbar_hits: Mutex::new(Vec::new()),
            toolbar_key: Mutex::new(String::new()),
            renderer: Mutex::new(None),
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
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (thread_shared, thread_title) = (shared.clone(), title);
        let ui = std::thread::Builder::new()
            .name("ggyc-win-ui".into())
            .spawn(move || ui_thread(thread_shared, thread_title, initial_size, ready_tx))
            .context("创建会话窗口线程失败")?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            failure => {
                let _ = ui.join();
                match failure {
                    Ok(Err(err)) => bail!(err),
                    _ => bail!("会话窗口线程意外退出"),
                }
            }
        }
        Ok(Self { shared, ui: Mutex::new(Some(ui)) })
    }

    /// 从主界面切回这个会话，最小化的窗口先还原。
    pub fn activate(&self) {
        let hwnd = self.shared.hwnd();
        if !hwnd.is_null() {
            unsafe { PostMessageW(hwnd, WM_APP_ACTIVATE, 0, 0) };
        }
    }

    /// A window may stay open on failure. Only Streaming has decoded video.
    pub fn stage(&self) -> SessionStage {
        self.shared.stage.lock().clone()
    }

    pub fn set_stage(&self, stage: SessionStage) {
        self.shared.set_stage(stage);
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
        self.shared.window_events.lock().pop_front()
    }

    /// 绑定一个 [`WinVideoSink`] 到当前窗口以开始视频解码与渲染（窗口本身保持打开）。
    pub fn attach_sink(&self) -> Result<WinVideoSink> {
        // GUI 可能已显示身份核对提示；不要覆盖它，也不要丢掉刚点击的取消。
        if !matches!(*self.shared.stage.lock(), SessionStage::Connecting { step: ConnectStep::StartingStream, .. }) {
            self.set_connecting(ConnectStep::StartingStream, None, "连接已建立，正在等待远程画面…");
        }
        let (input_tx, input_rx) = stream_client::input_channel();
        *self.shared.input_tx.lock() = Some(input_tx);
        self.shared.actions.lock().retain(|a| matches!(a, UiAction::Quit));
        let control = self.shared.control.load(Ordering::Relaxed);
        self.shared.push_action(UiAction::SetControl(control));
        let clipboard_session = crate::clipboard::ControllerClipboardHub::global().map(|hub| {
            let (ctrl, sess) = hub.register_session();
            *self.shared.clipboard_ctrl.lock() = Some(ctrl);
            sess
        });
        // 首个关键帧到来时再打开协商的解码器，避免 H.264 预热失败阻塞 HEVC 和备用显卡。
        Ok(WinVideoSink {
            shared: self.shared.clone(),
            owned_window: None,
            chain: None,
            pending_push: Arc::new(Mutex::new(HashMap::new())),
            decoded_samples: Arc::new(Mutex::new(VecDeque::new())),
            keyframe_needed: false,
            recovery: PlaybackRecovery::start(),
            input_rx: Some(input_rx),
            clipboard_session,
            audio: None,
            audio_retry: AudioRetry::default(),
            audio_output: AUDIO_OUTPUT,
            title_at: None,
            finished: false,
            pacer: None,
            playout_delay: None,
            audio_offset_ms: 0,
        })
    }

    pub fn close(&self) {
        let Some(ui) = self.ui.lock().take() else { return };
        let hwnd = self.shared.hwnd();
        if !hwnd.is_null() {
            unsafe { PostMessageW(hwnd, WM_APP_QUIT, 0, 0) };
        }
        let _ = ui.join();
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
        *self.shared.on_stats_mode.lock() = Some(Box::new(f));
    }

    /// 用户点工具条上的“文件传输”时调用 `f`（在窗口线程上，不能阻塞）。注册后工具条才显示这个按钮。
    pub fn on_file_transfer(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.shared.on_file_transfer.lock() = Some(Box::new(f));
        self.shared.render_toolbar();
    }

    /// 撤掉 [`Self::on_file_transfer`] 注册的回调，按钮随之隐藏。
    pub fn clear_file_transfer(&self) {
        *self.shared.on_file_transfer.lock() = None;
        self.shared.render_toolbar();
    }

    /// 顶部工具条用“小把手”模式：平时只在顶边 `center`（客户区宽度的比例，None 为正中）处显示一个
    /// 带向下箭头的半圆，点了才出来。会话开始前调用。
    pub fn set_toolbar_handle(&self, enabled: bool, center: Option<f32>) {
        self.shared.handle_mode.store(enabled, Ordering::Relaxed);
        *self.shared.handle_center.lock() = center.filter(|c| c.is_finite()).unwrap_or(0.5).clamp(0.0, 1.0);
        self.shared.request_overlay_refresh();
    }

    /// 设置当前会话窗口使用的快捷键前缀，立即生效。
    pub fn set_shortcut_prefix(&self, prefix: ShortcutPrefix) {
        self.shared.shortcut_prefix.store(prefix.to_u8(), Ordering::Relaxed);
    }

    /// 用户拖完小把手时调用 `f`（参数是新的水平位置，同 [`Self::set_toolbar_handle`]）。在窗口线程上调用。
    pub fn on_toolbar_handle_moved(&self, f: impl Fn(f32) + Send + Sync + 'static) {
        *self.shared.on_handle_moved.lock() = Some(Box::new(f));
    }

    /// 窗口关闭（[`Self::close`]）后它最后的普通大小，逻辑像素；还没关或取不到时为 `None`。
    pub fn closed_size(&self) -> Option<(u32, u32)> {
        *self.shared.closed_size.lock()
    }

    /// 取消配对时立即吊销当前会话的剪贴板同步（不清空本机用户剪贴板）。
    pub fn revoke_clipboard(&self) {
        if let Some(ctrl) = self.shared.clipboard_ctrl.lock().as_ref() {
            ctrl.revoke();
        }
        self.shared.push_action(UiAction::RevokeClipboard);
    }
}

impl Drop for WinSessionHandle {
    fn drop(&mut self) {
        self.close();
    }
}

fn sink_tail(prefer_d3d11: bool) -> &'static str {
    const QUEUE: &str = "queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream";
    let has = |name: &str| gst::ElementFactory::find(name).is_some();
    static D3D12: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    static D3D11: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if !(prefer_d3d11 && has("d3d11videosink")) && has("d3d12videosink") && has("d3d11download") {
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

const D3D12_CAPS: &str = "video/x-raw(memory:D3D12Memory)";

/// 解码器给的纹理比画面大：编码器按块对齐，1080p 实际有 1088 行，3440 宽的 HEVC 可能有 3456 宽。
fn has_padding(meta: &gstreamer_video::VideoMeta) -> bool {
    let rows = match (meta.offset().get(1), meta.stride().first()) {
        (Some(&offset), Some(&stride)) if stride > 0 => offset / stride as usize,
        _ => return false,
    };
    // 每行字节数按显卡要求对齐过，看不出宽度垫了多少，只能按 HEVC 最大的块（64）判断。
    // 有的编码器对齐得少，这时只是多复制一次，画面不受影响
    rows != meta.height() as usize || !meta.width().is_multiple_of(64)
}

/// 直接上屏时去掉解码纹理里的填充。`d3d12videosink` 遇到填充会少取半个像素，画面越往下（往右）错得越多，
/// 文字会发虚。让 `trim` 按原尺寸逐点复制一份就没有填充了；
/// 格式不变时它会直接放行、不复制，所以借 P010 让它动起来。
fn trim_padding(trim: &gst::Element, trimmed: gst::Element) {
    let Some(input) = trim.static_pad("sink") else { return };
    let checked = AtomicBool::new(false);
    // 要在 trim 的入口看：改输出格式和它处理画面在同一个线程上，不会改到一半
    input.add_probe(gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        match &info.data {
            // 换分辨率后重新看
            Some(gst::PadProbeData::Event(ev)) if ev.type_() == gst::EventType::Caps => {
                checked.store(false, Ordering::Relaxed);
            }
            Some(gst::PadProbeData::Buffer(buf)) if !checked.swap(true, Ordering::Relaxed) => {
                let padded = buf.meta::<gstreamer_video::VideoMeta>().is_some_and(|m| has_padding(&m));
                diag::log!("win-client: direct output, trim padding={padded}");
                let format = if padded { ",format=P010_10LE" } else { "" };
                trimmed.set_property_from_str("caps", &format!("{D3D12_CAPS}{format}"));
            }
            _ => {}
        }
        gst::PadProbeReturn::Ok
    });
}

const MAX_DECODE_BACKLOG: usize = 24;
const MAX_DECODE_WAIT: Duration = Duration::from_millis(400);

struct Chain {
    codec: Codec,
    /// 解码用的显卡（None 为默认那块）
    decoder_device: Option<u32>,
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    vsink: gst::Element,
    render: RenderProgress,
    decoded_since_check: bool,
}

impl Drop for Chain {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

use stream_client::audio::{AudioFrame, AudioJitter, AudioLimits, AudioRetry, opus_packet_duration};

/// 控制端声音播放，使用与 Mac 共用的按序号排期的缓冲。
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

/// 声音偏移为正时声音缓冲要多攒的量。
fn audio_extra(offset_ms: i32) -> Duration {
    Duration::from_millis(offset_ms.max(0) as u64)
}

fn ct(d: Duration) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(d.as_nanos() as u64)
}

/// 没收到的一段发 GAP 事件，和包一起排队，`opusdec` 收到后按时长补声音（空缓冲会被它忽略）。
fn push_audio_frame(appsrc: &gst_app::AppSrc, frame: AudioFrame) -> Result<()> {
    if frame.payload.is_empty() {
        let gap = gst::event::Gap::builder(ct(frame.pts)).duration(ct(frame.dur)).build();
        anyhow::ensure!(appsrc.send_event(gap), "音频 GAP 事件没有送进管线");
        return Ok(());
    }
    let mut buffer = gst::Buffer::from_slice(frame.payload);
    let b = buffer.get_mut().unwrap();
    b.set_pts(ct(frame.pts));
    b.set_duration(ct(frame.dur));
    if frame.discont {
        b.set_flags(gst::BufferFlags::DISCONT);
    }
    appsrc.push_buffer(buffer).map_err(|e| anyhow::anyhow!("音频 push_buffer 失败: {e:?}"))?;
    Ok(())
}

const AUDIO_OUTPUT: &str = "wasapi2sink low-latency=true sync=true buffer-time=20000 latency-time=10000";

impl AudioPlayback {
    fn new(output: &str) -> Result<Self> {
        let desc = format!("appsrc name=src is-live=true format=time do-timestamp=false max-buffers=0 max-bytes=0 max-time=0 \
                    caps=\"audio/x-opus,rate=48000,channels=2,channel-mapping-family=0\" ! \
                    opusdec plc=true ! audioconvert ! audioresample ! {output}");
        let pipeline = gst::parse::launch(&desc)
            .context("创建声音播放管线失败")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("launch 结果不是 GstPipeline"))?;
        let appsrc = pipeline
            .by_name("src")
            .context("找不到音频 appsrc")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| anyhow::anyhow!("src 不是 AppSrc"))?;
        pipeline.set_latency(Some(gst::ClockTime::ZERO));
        crate::start_pipeline(&pipeline).context("启动声音播放失败")?;
        Ok(Self { pipeline, appsrc, jitter: AudioJitter::new(AudioLimits::WASAPI) })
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
        let dur = opus_packet_duration(payload).unwrap_or(Duration::from_millis(10));
        let now = self.pipeline.current_running_time().unwrap_or(gst::ClockTime::ZERO);
        let frames = self.jitter.push(seq, payload, dur, Duration::from_nanos(now.nseconds()));
        self.play(frames)
    }

    /// 没有新包时也要定期调用，见 [`AudioJitter::poll`]。
    fn poll(&mut self) -> Result<()> {
        let now = self.pipeline.current_running_time().unwrap_or(gst::ClockTime::ZERO);
        let frames = self.jitter.poll(Duration::from_nanos(now.nseconds()));
        self.play(frames)
    }

    fn play(&self, frames: Vec<AudioFrame>) -> Result<()> {
        for frame in frames {
            push_audio_frame(&self.appsrc, frame)?;
        }
        Ok(())
    }
}

impl Drop for AudioPlayback {
    fn drop(&mut self) {
        let s = self.jitter.stats();
        diag::log!(
            "win-client: audio jitter buffer pushed={} late_rebase={} backlog_drop={} old_drop={} reordered={} concealed={} resync={} max_target_ms={} final_target_ms={}",
            s.pushed,
            s.rebased_late,
            s.dropped_backlog,
            s.dropped_old,
            s.reordered,
            s.concealed,
            s.resynced,
            s.max_target_ms,
            self.jitter.target().as_millis()
        );
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod audio_tests;
#[cfg(test)]
mod direct_output_tests;
mod video_pacer;
mod playback_recovery;
use playback_recovery::{PlaybackRecovery, RenderProgress};
use video_pacer::{PacedFrame, Pending, VideoPacer, push_paced};

pub struct WinVideoSink {
    shared: Arc<Shared>,
    /// 由 `WinVideoSink::new`（CLI 路径）自建窗口时持有；由 `WinSessionHandle::attach_sink` 挂载时为 `None`。
    owned_window: Option<WinSessionHandle>,
    chain: Option<Chain>,
    pending_push: Pending,
    decoded_samples: Arc<Mutex<VecDeque<DecodeSample>>>,
    keyframe_needed: bool,
    recovery: PlaybackRecovery,
    input_rx: Option<stream_client::LocalInputReceiver>,
    clipboard_session: Option<Box<dyn stream_client::ClientClipboardSession>>,
    audio: Option<AudioPlayback>,
    audio_retry: AudioRetry,
    /// 声音输出元素，测试时换掉
    audio_output: &'static str,
    title_at: Option<Instant>,
    finished: bool,
    /// 准点送帧的线程（第一次要准点送时才开）和还在它手里的帧数
    pacer: Option<VideoPacer>,
    /// 画面的播放缓冲（声音跟着攒）
    playout_delay: Option<Duration>,
    /// 声音偏移（毫秒，正数声音更晚；负数时把画面推迟这么多）
    audio_offset_ms: i32,
}

impl WinVideoSink {
    /// CLI 模式入口：在首帧到达前保持等待状态。
    pub fn new(title: &str, control: bool) -> Result<Self> {
        let handle = WinSessionHandle::open(title, control, true, SessionStage::Connecting {
            step: ConnectStep::StartingStream, round: None, detail: "连接已建立，正在等待远程画面…".into(),
        }, None)?;
        let mut sink = handle.attach_sink()?;
        sink.owned_window = Some(handle);
        Ok(sink)
    }

    fn reset_video(&mut self) {
        self.pacer = None;
        self.chain = None;
        self.pending_push.lock().clear();
        // finish 后还要取一次最后的解码统计，只有重建时才丢弃旧管线的样本。
        if !self.finished {
            self.decoded_samples.lock().clear();
        }
    }

    fn audio_failed(&mut self, err: &anyhow::Error) {
        self.audio = None;
        if self.audio_retry.failed(Instant::now()) {
            diag::warn!("client: audio playback failed, will keep retrying: {err:#}");
        }
    }

    fn show_recovery(&mut self, detail: &'static str) {
        self.recovery.waiting(Instant::now());
        if !matches!(*self.shared.stage.lock(), SessionStage::Recovering { detail: shown } if shown == detail) {
            self.shared.set_stage(SessionStage::Recovering { detail });
        }
    }

    fn recover_video(&mut self, codec: Codec, device: Option<u32>, reason: &str) -> Result<()> {
        let available = crate::gpus::available_decoders().iter().filter_map(|d| {
            gst::ElementFactory::find(&d.element(codec)?).map(|_| d.device)
        });
        let next = if self.direct_output(codec, &self.decoder_element(codec, device)?).is_some() {
            self.recovery.give_up_direct();
            Some(device)
        } else {
            self.recovery.retry(device, available)
        };
        let Some(next) = next else {
            diag::warn!("win-client: playback failed after retries: {reason}");
            bail!("本机解码或显示画面失败。请检查显卡驱动，或从托盘完全退出 GG远程 后重新打开。\n{reason}");
        };
        diag::warn!("win-client: rebuilding {codec} playback, decoder={device:?} next={next:?}: {reason}");
        *self.shared.decoder_device.lock() = next;
        self.keyframe_needed = true;
        self.show_recovery(if next == device {
            "本机视频播放异常，正在重新初始化解码器和显示窗口…"
        } else {
            "本机解码器不可用，正在尝试其他显卡…"
        });
        self.reset_video();
        Ok(())
    }

    /// 选了别的显卡、而且那块显卡能解这个格式时用它，否则用默认的。
    fn decoder_element(&self, codec: Codec, device: Option<u32>) -> Result<String> {
        let (_, _, default_dec, _) =
            decode_elements(codec).with_context(|| format!("Windows 端不支持解码 {codec}"))?;
        Ok(device
            .and_then(|device| {
                crate::gpus::available_decoders().iter().find(|d| d.device == device)?.element(codec)
            })
            .filter(|name| gst::ElementFactory::find(name).is_some())
            .unwrap_or_else(|| default_dec.to_string()))
    }

    /// 在 `d3d11_decoder` 那块显卡上用 D3D12 解码并直接上屏：画面一直留在显存里，不用拷回内存再传上去。
    /// 返回解码器和它后面的部分；这次会话里出过错、或者没有对应的元素时为 None。
    fn direct_output(&self, codec: Codec, d3d11_decoder: &str) -> Option<(String, String)> {
        if self.recovery.direct_failed || gst::ElementFactory::find("d3d12videosink").is_none() {
            return None;
        }
        let (decoder, adapter) = crate::gpus::d3d12_decoder(codec, d3d11_decoder)?;
        // 后面的元素要指定同一块显卡，否则用默认的那块，画面又得跨显卡拷贝。
        // 解码器开始时会问下游怎么分配画面，要等转换和输出都初始化完才有回答，核显上超过 200 ms，
        // 期间积压的帧可能触发重建。它自己分配就行，所以不往下问
        Some((decoder, format!(
            "{D3D12_CAPS} ! identity drop-allocation=true ! \
             queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream ! \
             d3d12convert name=trim adapter={adapter} method=nearest-neighbour ! \
             capsfilter name=trimmed caps={D3D12_CAPS} ! \
             d3d12videosink name=vsink adapter={adapter} sync=false"
        )))
    }

    fn build_chain(&self, codec: Codec, decoder_device: Option<u32>) -> Result<Chain> {
        let (media, parser, _, dec_props) =
            decode_elements(codec).with_context(|| format!("Windows 端不支持解码 {codec}"))?;
        let d3d11_dec = self.decoder_element(codec, decoder_device)?;
        let (dec, tail) = self
            .direct_output(codec, &d3d11_dec)
            .unwrap_or_else(|| (d3d11_dec, sink_tail(self.recovery.prefer_d3d11).to_string()));
        let src = crate::decoder::video_appsrc(media);
        let desc = format!(
            "{src} ! \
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
        let overlay = vsink.clone()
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
        if let (Some(trim), Some(trimmed)) = (pipeline.by_name("trim"), pipeline.by_name("trimmed")) {
            trim_padding(&trim, trimmed);
        }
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
                            let mut map = pending.lock();
                            let done = map.remove(&pts_ns);
                            if let Some((frame_id, _, _)) = done {
                                map.retain(|_, v| v.0 > frame_id);
                            }
                            done
                        };
                        if let Some((frame_id, capture_ts_us, pushed_at)) = done {
                            samples.lock().push_back(DecodeSample {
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
                            shared.request_overlay_refresh();
                        }
                    }
                    _ => {}
                }
                gst::PadProbeReturn::Ok
            },
        );

        crate::start_pipeline(&pipeline).context("启动 Windows 播放管线失败")?;
        diag::log!("win-client: playback pipeline started: {desc}");
        Ok(Chain {
            codec, decoder_device, pipeline, appsrc, vsink,
            render: RenderProgress::default(), decoded_since_check: false,
        })
    }
}

impl VideoSink for WinVideoSink {
    fn check_video_health(&mut self, host_recovering: bool) -> Result<()> {
        let now = Instant::now();
        if self.recovery.expired(now) {
            bail!("长时间没有收到可显示的画面。请重试连接，或检查远程设备的显卡和被控服务。");
        }
        if let Some(chain) = self.chain.as_mut() {
            let (codec, device) = (chain.codec, chain.decoder_device);
            if self.pacer.as_ref().is_some_and(VideoPacer::failed) {
                return self.recover_video(codec, device, "视频送帧线程异常退出");
            }
            if let Some(bus) = chain.pipeline.bus()
                && let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos])
            {
                let reason = match msg.view() {
                    gst::MessageView::Error(e) => {
                        let src = e.src().map(|s| s.name().to_string()).unwrap_or_default();
                        format!("播放管线出错 [{src}] {}", e.error())
                    }
                    _ => "播放管线意外结束".into(),
                };
                return self.recover_video(codec, device, &reason);
            }
            let decoded = std::mem::take(&mut chain.decoded_since_check);
            let visible = self.shared.is_streaming() && unsafe { IsIconic(self.shared.hwnd()) == 0 };
            if let Ok(rendered) = chain.vsink.property::<gst::Structure>("stats").get::<u64>("rendered")
                && chain.render.stalled(now, rendered, decoded && visible)
            {
                return self.recover_video(codec, device, "解码仍在运行，显示窗口连续两秒未渲染新帧");
            }
        }
        if host_recovering {
            self.show_recovery("远程设备正在重新初始化画面采集和编码…");
        } else if self.recovery.stalled(now) && self.shared.is_streaming() {
            self.show_recovery("正在等待新的远程画面…");
        }
        Ok(())
    }

    fn network_starved(&mut self) {
        self.recovery.network_starved(Instant::now());
    }

    fn supported_codecs(&self) -> Vec<Codec> {
        crate::decoder::supported_decode_codecs()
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
        let decoder_device = *self.shared.decoder_device.lock();
        if self.chain.as_ref().is_none_or(|c| c.codec != frame.codec || c.decoder_device != decoder_device) {
            if !frame.is_keyframe {
                self.keyframe_needed = true;
                return Ok(());
            }
            self.reset_video();
            match self.build_chain(frame.codec, decoder_device) {
                Ok(chain) => self.chain = Some(chain),
                Err(err) => return self.recover_video(frame.codec, decoder_device, &format!("{err:#}")),
            }
        }
        let (backlog, oldest_wait) = {
            let map = self.pending_push.lock();
            let oldest = map.values().map(|v| v.2).min();
            (map.len(), oldest.map_or(Duration::ZERO, |t| t.elapsed()))
        };
        if backlog > MAX_DECODE_BACKLOG && oldest_wait > MAX_DECODE_WAIT {
            return self.recover_video(frame.codec, decoder_device, &format!("解码器积压了 {backlog} 帧"));
        }
        let chain = self.chain.as_ref().expect("上面刚建好");
        let pts_ns = u64::from(frame.frame_id) * 1_000_000;
        let mut buf = gst::Buffer::from_slice(frame.payload.clone());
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
        if due.is_some() && self.pacer.is_none() {
            self.pacer = Some(VideoPacer::start(self.pending_push.clone())?);
        }
        let submitted = match &self.pacer {
            Some(pacer) => pacer.submit(job),
            None => push_paced(&self.pending_push, job),
        };
        if !submitted {
            return self.recover_video(frame.codec, decoder_device, "视频帧提交失败");
        }
        Ok(())
    }

    fn drain_decode_samples(&mut self) -> Vec<DecodeSample> {
        let samples: Vec<_> = self.decoded_samples.lock().drain(..).collect();
        if !self.finished && let Some(ds) = samples.last() {
            if let Some(chain) = self.chain.as_mut() {
                chain.decoded_since_check = true;
            }
            if self.recovery.decoded(ds.decoded_at) {
                self.shared.set_stage(SessionStage::Streaming);
            }
        }
        samples
    }

    fn update_hud(&mut self, hud: &HudSnapshot) {
        self.shared.audio_enabled.store(hud.audio_enabled, Ordering::Relaxed);
        let mut merged = hud.clone();
        {
            let mut pending = self.shared.pending_monitor.lock();
            if let Some((want, at)) = *pending {
                let still_exists = merged.monitors.iter().any(|m| m.index as i32 == want);
                let active = effective_monitor_index(&merged.monitors, merged.active_monitor);
                if at.elapsed() < Duration::from_secs(1) && still_exists && active != Some(want) {
                    merged.active_monitor = want;
                } else {
                    *pending = None;
                }
            }
        }
        *self.shared.hud.lock() = Some(merged.clone());
        self.shared.suggest_lower_profile(&merged);
        self.shared.request_overlay_refresh();

        if self.title_at.is_some_and(|t| t.elapsed().as_millis() < 500) {
            return;
        }
        self.title_at = Some(Instant::now());
        let ms = |v: Option<f64>| v.map_or("-".to_string(), |v| format!("{v:.1}"));
        let control = if self.shared.control.load(Ordering::Relaxed) { "控制中" } else { "仅观看" };
        let stats = format!("{}  ·  RTT {} ms  ·  {:.1} Mbps  ·  {control}", hud.profile_label, ms(hud.rtt_ms), hud.rx_mbps);
        // 任务栏上的标题；自绘标题栏里设备名加粗、这一串统计用灰字跟在后面
        *self.shared.title.lock() = format!("GG远程 — {}  {stats}", self.shared.device_name);
        *self.shared.caption_sub.lock() = stats;
        unsafe { PostMessageW(self.shared.hwnd(), WM_APP_TITLE, 0, 0) };
    }

    fn poll_ui_action(&mut self) -> Option<UiAction> {
        self.shared.actions.lock().pop_front()
    }

    fn take_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_needed)
    }

    fn take_input_events(&mut self) -> Option<stream_client::LocalInputReceiver> {
        self.input_rx.take()
    }

    fn supports_clipboard(&self) -> bool {
        self.clipboard_session.is_some()
    }

    fn take_clipboard_session(&mut self) -> Option<Box<dyn stream_client::ClientClipboardSession>> {
        self.clipboard_session.take()
    }

    fn push_audio(&mut self, seq: u32, payload: &[u8]) {
        if self.finished || !self.shared.audio_enabled.load(Ordering::Relaxed) {
            return;
        }
        if self.audio.is_none() {
            if !self.audio_retry.ready(Instant::now()) {
                return;
            }
            match AudioPlayback::new(self.audio_output) {
                Ok(mut playback) => {
                    diag::log!("win-client: audio playback started");
                    playback.set_floor(self.playout_delay);
                    playback.set_extra(audio_extra(self.audio_offset_ms));
                    self.audio = Some(playback)
                }
                Err(err) => {
                    self.audio_failed(&err);
                    return;
                }
            }
        }
        if let Some(playback) = &mut self.audio
            && let Err(err) = playback.push(seq, payload)
        {
            self.audio_failed(&err);
        }
    }

    fn poll_audio(&mut self) {
        if let Some(playback) = &mut self.audio
            && let Err(err) = playback.poll()
        {
            self.audio_failed(&err);
        }
    }

    fn supports_cursor_position(&self) -> bool {
        self.shared.view_cursor_hwnd.load(Ordering::Relaxed) != 0
    }

    fn set_remote_cursor_position(&mut self, position: Option<stream_client::RemoteCursorPosition>) {
        *self.shared.view_cursor_position.lock() = position;
        unsafe { PostMessageW(self.shared.hwnd(), WM_APP_CURSOR_POSITION, 0, 0) };
    }

    fn set_remote_cursor(&mut self, shape: &CursorShape, source_width_px: u32) {
        if !shape.is_valid() {
            return;
        }
        *self.shared.cursor_src.lock() = Some((shape.clone(), source_width_px));
        unsafe { PostMessageW(self.shared.hwnd(), WM_APP_CURSOR, 0, 0) };
    }

    fn set_relative_mouse_supported(&mut self, supported: bool) {
        self.shared.host_relative_mouse.store(supported, Ordering::Relaxed);
        self.shared.request_relative_mouse_sync();
    }

    fn set_remote_cursor_visible(&mut self, visible: bool) {
        self.shared.cursor_visible.store(visible, Ordering::Relaxed);
        if visible
            && RelativeMouseOverride::from_u8(self.shared.relative_mouse_override.load(Ordering::Relaxed))
                == RelativeMouseOverride::ForceOff
        {
            self.shared.relative_mouse_override.store(RelativeMouseOverride::Auto.to_u8(), Ordering::Relaxed);
        }
        unsafe { PostMessageW(self.shared.hwnd(), WM_APP_CURSOR_POSITION, 0, 0) };
        self.shared.request_relative_mouse_sync();
        refresh_cursor(&self.shared);
    }

    fn finish(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        // 窗口会跨会话复用，旧连接的光标不能留到重连后（新主机可能只支持内嵌）。
        *self.shared.view_cursor_position.lock() = None;
        *self.shared.cursor_src.lock() = None;
        self.shared.cursor_visible.store(true, Ordering::Relaxed);
        self.shared.host_relative_mouse.store(false, Ordering::Relaxed);
        self.shared.relative_mouse_override.store(RelativeMouseOverride::Auto.to_u8(), Ordering::Relaxed);
        self.shared.relative_mouse_rearm.store(false, Ordering::Relaxed);
        self.shared.request_relative_mouse_sync();
        unsafe { PostMessageW(self.shared.hwnd(), WM_APP_CURSOR, 0, 0) };
        self.audio = None;
        self.clipboard_session = None;
        if let Some(ctrl) = self.shared.clipboard_ctrl.lock().take() {
            ctrl.revoke();
            ctrl.unregister();
        }
        // 准点线程收完手里的帧就退出
        self.reset_video();
        *self.shared.input_tx.lock() = None;
        if let Some(win) = self.owned_window.take() {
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


#[test]
fn retain_capture_until_the_last_mouse_button_is_up() {
    for down in [1, 2, 0x10, 0x20, 0x40, 3] { assert!(!no_mouse_buttons(down)); }
    assert!(no_mouse_buttons(0x0001_000c));
}

#[cfg(test)]
mod hotkey_tests {
    use super::*;
    use stream_proto::MonitorInfo;

    fn mon(index: u32, is_primary: bool) -> MonitorInfo {
        MonitorInfo { index, name: format!("M{}", index + 1), width: 1920, height: 1080, is_primary }
    }

    #[test]
    fn ctrl_left_alt_matches_exact_prefix_and_rejects_altgr_and_extra_mods() {
        let mut st = KeyboardState::default();
        // 左 Ctrl + 左 Alt + ~
        st.handle_key(HID_LCTRL, true, true, ShortcutPrefix::CtrlLeftAlt, false);
        st.handle_key(HID_LALT, true, true, ShortcutPrefix::CtrlLeftAlt, false);
        let out = st.handle_key(HID_GRAVE, true, true, ShortcutPrefix::CtrlLeftAlt, false);
        assert_eq!(out, KeyOutcome { release_remote: true, action: KeyAction::Swallow(Some(HOTKEY_CYCLE_MONITOR)) });
        // 长按只触发一次
        let repeat = st.handle_key(HID_GRAVE, true, true, ShortcutPrefix::CtrlLeftAlt, false);
        assert_eq!(repeat, KeyOutcome { release_remote: false, action: KeyAction::Swallow(None) });
        // 即使先松掉修饰键，触发键抬起和修饰键抬起都仍被吞掉，不漏给远端
        assert_eq!(
            st.handle_key(HID_LALT, false, true, ShortcutPrefix::CtrlLeftAlt, false),
            KeyOutcome { release_remote: false, action: KeyAction::Swallow(None) }
        );
        assert_eq!(
            st.handle_key(HID_LCTRL, false, true, ShortcutPrefix::CtrlLeftAlt, false),
            KeyOutcome { release_remote: false, action: KeyAction::Swallow(None) }
        );
        assert_eq!(
            st.handle_key(HID_GRAVE, false, true, ShortcutPrefix::CtrlLeftAlt, false),
            KeyOutcome { release_remote: false, action: KeyAction::Swallow(None) }
        );

        // 右 Ctrl + 左 Alt + 2 同样匹配
        st.handle_key(HID_RCTRL, true, true, ShortcutPrefix::CtrlLeftAlt, false);
        st.handle_key(HID_LALT, true, true, ShortcutPrefix::CtrlLeftAlt, false);
        assert_eq!(
            st.handle_key(HID_2, true, true, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::Swallow(Some(HOTKEY_MONITOR_2))
        );
        st.on_kill_focus();

        // AltGr（左 Ctrl + 右 Alt）透传给远端
        st.handle_key(HID_LCTRL, true, true, ShortcutPrefix::CtrlLeftAlt, false);
        st.handle_key(HID_RALT, true, true, ShortcutPrefix::CtrlLeftAlt, false);
        assert_eq!(
            st.handle_key(HID_1, true, true, ShortcutPrefix::CtrlLeftAlt, false),
            KeyOutcome { release_remote: false, action: KeyAction::ForwardRemote }
        );
        st.on_kill_focus();

        // 额外按 Shift 或 Win 不匹配默认前缀
        for extra in [HID_LSHIFT, HID_RSHIFT, HID_LGUI, HID_RGUI, HID_RALT] {
            st.handle_key(HID_LCTRL, true, true, ShortcutPrefix::CtrlLeftAlt, false);
            st.handle_key(HID_LALT, true, true, ShortcutPrefix::CtrlLeftAlt, false);
            st.handle_key(extra, true, true, ShortcutPrefix::CtrlLeftAlt, false);
            assert_eq!(
                st.handle_key(HID_Q, true, true, ShortcutPrefix::CtrlLeftAlt, false).action,
                KeyAction::ForwardRemote,
                "extra modifier {extra:#x} should prevent CtrlLeftAlt hotkey"
            );
            st.on_kill_focus();
        }
    }

    #[test]
    fn plain_keys_keypad_and_legacy_prefix_behave_correctly() {
        let mut st = KeyboardState::default();
        // 普通数字、~ 与小键盘 1..4 照常转发
        for hid in [HID_GRAVE, HID_1, HID_4, 0x59, 0x5A, 0x5B, 0x5C] {
            assert_eq!(
                st.handle_key(hid, true, true, ShortcutPrefix::CtrlLeftAlt, false).action,
                KeyAction::ForwardRemote
            );
            assert_eq!(
                st.handle_key(hid, false, true, ShortcutPrefix::CtrlLeftAlt, false).action,
                KeyAction::ForwardRemote
            );
        }

        // 先按 ~ 再按前缀不误触发
        st.handle_key(HID_GRAVE, true, true, ShortcutPrefix::CtrlLeftAlt, false);
        st.handle_key(HID_LCTRL, true, true, ShortcutPrefix::CtrlLeftAlt, false);
        assert_eq!(
            st.handle_key(HID_LALT, true, true, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::ForwardRemote
        );
        st.on_kill_focus();

        // 旧前缀需要 Shift；不带 Shift 的 Ctrl + 左 Alt 透传
        st.handle_key(HID_LCTRL, true, true, ShortcutPrefix::CtrlAltShift, false);
        st.handle_key(HID_LALT, true, true, ShortcutPrefix::CtrlAltShift, false);
        assert_eq!(
            st.handle_key(HID_Z, true, true, ShortcutPrefix::CtrlAltShift, false).action,
            KeyAction::ForwardRemote
        );
        // 未松开已发给远端的 Z 时补按 Shift，Z 的重复按下仍透传远端
        st.handle_key(HID_LSHIFT, true, true, ShortcutPrefix::CtrlAltShift, false);
        assert_eq!(
            st.handle_key(HID_Z, true, true, ShortcutPrefix::CtrlAltShift, false).action,
            KeyAction::ForwardRemote
        );
        // 松开 Z 再按，补齐旧前缀后匹配
        assert_eq!(
            st.handle_key(HID_Z, false, true, ShortcutPrefix::CtrlAltShift, false).action,
            KeyAction::ForwardRemote
        );
        assert_eq!(
            st.handle_key(HID_Z, true, true, ShortcutPrefix::CtrlAltShift, false).action,
            KeyAction::Swallow(Some(HOTKEY_CONTROL))
        );
        // 额外按 Win 则不匹配旧前缀
        st.handle_key(HID_LGUI, true, true, ShortcutPrefix::CtrlAltShift, false);
        assert_eq!(
            st.handle_key(HID_F, true, true, ShortcutPrefix::CtrlAltShift, false).action,
            KeyAction::ForwardRemote
        );
        st.on_kill_focus();

        // 旧前缀支持小键盘以外的 1..4 / ~ / F / Q
        st.handle_key(HID_LCTRL, true, true, ShortcutPrefix::CtrlAltShift, false);
        st.handle_key(HID_RALT, true, true, ShortcutPrefix::CtrlAltShift, false);
        st.handle_key(HID_RSHIFT, true, true, ShortcutPrefix::CtrlAltShift, false);
        assert_eq!(
            st.handle_key(HID_4, true, true, ShortcutPrefix::CtrlAltShift, false).action,
            KeyAction::Swallow(Some(HOTKEY_MONITOR_4))
        );
        assert_eq!(
            st.handle_key(HID_GRAVE, true, true, ShortcutPrefix::CtrlAltShift, false).action,
            KeyAction::Swallow(Some(HOTKEY_CYCLE_MONITOR))
        );
        assert_eq!(
            st.handle_key(0x59, true, true, ShortcutPrefix::CtrlAltShift, false).action,
            KeyAction::ForwardRemote
        );
    }

    #[test]
    fn control_transitions_do_not_stick_local_or_remote_keys() {
        let mut st = KeyboardState::default();
        // 仅观看模式下按住 Ctrl+左Alt+Z 切到控制：本地已按下的修饰键抬起时必须仍放行给本机，且按住前缀能继续切屏
        assert_eq!(
            st.handle_key(HID_LCTRL, true, false, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::PassLocal
        );
        assert_eq!(
            st.handle_key(HID_LALT, true, false, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::PassLocal
        );
        assert_eq!(
            st.handle_key(HID_Z, true, false, ShortcutPrefix::CtrlLeftAlt, false),
            KeyOutcome { release_remote: false, action: KeyAction::Swallow(Some(HOTKEY_CONTROL)) }
        );
        assert_eq!(
            st.handle_key(HID_Z, false, true, ShortcutPrefix::CtrlLeftAlt, false),
            KeyOutcome { release_remote: false, action: KeyAction::Swallow(None) }
        );
        // 现已处于 control=true，继续按 ~ 仍能触发切屏
        assert_eq!(
            st.handle_key(HID_GRAVE, true, true, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::Swallow(Some(HOTKEY_CYCLE_MONITOR))
        );
        // 抬起当初放行给本机的修饰键，必须继续 PassLocal
        assert_eq!(
            st.handle_key(HID_LALT, false, true, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::PassLocal
        );
        assert_eq!(
            st.handle_key(HID_LCTRL, false, true, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::PassLocal
        );

        // 控制模式下切到仅观看：远端键被移入 swallowed，抬起吞掉，但前缀仍保留
        assert_eq!(
            st.handle_key(HID_LCTRL, true, true, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::ForwardRemote
        );
        assert_eq!(
            st.handle_key(HID_LALT, true, true, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::ForwardRemote
        );
        assert!(st.on_control_disabled());
        // 此时 control=false，按住的 Ctrl+左Alt 仍可触发 Z 切回控制
        assert_eq!(
            st.handle_key(HID_Z, true, false, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::Swallow(Some(HOTKEY_CONTROL))
        );
        // 重复按下已释放的修饰键被吞掉，抬起也吞掉
        assert_eq!(
            st.handle_key(HID_LALT, true, true, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::Swallow(None)
        );
        assert_eq!(
            st.handle_key(HID_LALT, false, true, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::Swallow(None)
        );
        assert_eq!(
            st.handle_key(HID_LCTRL, false, true, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::Swallow(None)
        );

        // 失去焦点清空全部集合，返回之前是否有远端键
        st.handle_key(0x04, true, true, ShortcutPrefix::CtrlLeftAlt, false);
        assert!(st.on_kill_focus());
        assert!(!st.on_kill_focus());
        assert_eq!(
            st.handle_key(0x04, false, true, ShortcutPrefix::CtrlLeftAlt, false).action,
            KeyAction::PassLocal
        );
    }

    #[test]
    fn relative_mouse_policy_and_clip_rect_at_cursor() {
        assert!(should_lock_relative_mouse(true, true, true, true, false, false, false, false, RelativeMouseOverride::Auto));
        assert!(!should_lock_relative_mouse(true, true, true, true, false, false, false, true, RelativeMouseOverride::Auto));
        assert!(should_lock_relative_mouse(true, true, true, true, false, false, false, true, RelativeMouseOverride::ForceOn));
        assert!(!should_lock_relative_mouse(true, true, true, true, false, false, false, false, RelativeMouseOverride::ForceOff));
        assert!(!should_lock_relative_mouse(false, true, true, true, false, false, false, false, RelativeMouseOverride::ForceOn));
        assert!(!should_lock_relative_mouse(true, true, false, true, false, false, false, false, RelativeMouseOverride::ForceOn));
        assert!(!should_lock_relative_mouse(true, true, true, true, true, false, false, false, RelativeMouseOverride::ForceOn));
        assert!(!should_lock_relative_mouse(true, true, true, true, false, true, false, false, RelativeMouseOverride::ForceOn));
        assert!(!should_lock_relative_mouse(true, true, true, true, false, false, true, false, RelativeMouseOverride::ForceOn));

        let bounds = RECT { left: 100, top: 200, right: 500, bottom: 400 };
        let inside = clip_rect_at_cursor(POINT { x: 250, y: 310 }, bounds).unwrap();
        assert_eq!((inside.left, inside.top, inside.right, inside.bottom), (250, 310, 251, 311));
        let outside = clip_rect_at_cursor(POINT { x: 10, y: 999 }, bounds).unwrap();
        assert_eq!((outside.left, outside.top, outside.right, outside.bottom), (100, 399, 101, 400));
        assert!(clip_rect_at_cursor(POINT { x: 0, y: 0 }, RECT { left: 10, top: 10, right: 10, bottom: 20 }).is_none());

        assert_eq!(below_toolbar(bounds, 256).top, 256);
        assert_eq!(below_toolbar(bounds, 150).top, 200);
        assert_eq!(below_toolbar(bounds, 900).top, 399);
    }

    #[test]
    fn relative_mouse_hotkey_and_gameplay_repeat_suppression() {
        let mut st = KeyboardState::default();
        // Relative mode suppresses repeated W/A/S/D while keeping initial down and up.
        for hid in [0x1A, 0x04, 0x16, 0x07] {
            assert_eq!(
                st.handle_key(hid, true, true, ShortcutPrefix::CtrlLeftAlt, true).action,
                KeyAction::ForwardRemote
            );
            assert_eq!(
                st.handle_key(hid, true, true, ShortcutPrefix::CtrlLeftAlt, true).action,
                KeyAction::Swallow(None)
            );
            assert_eq!(
                st.handle_key(hid, false, true, ShortcutPrefix::CtrlLeftAlt, true).action,
                KeyAction::ForwardRemote
            );
        }
        // Editing and navigation keys still repeat.
        for hid in [0x2A, 0x4C, 0x50] {
            assert_eq!(
                st.handle_key(hid, true, true, ShortcutPrefix::CtrlLeftAlt, true).action,
                KeyAction::ForwardRemote
            );
            assert_eq!(
                st.handle_key(hid, true, true, ShortcutPrefix::CtrlLeftAlt, true).action,
                KeyAction::ForwardRemote
            );
            assert_eq!(
                st.handle_key(hid, false, true, ShortcutPrefix::CtrlLeftAlt, true).action,
                KeyAction::ForwardRemote
            );
        }
        // Prefix + M toggles relative mouse without leaking M.
        st.handle_key(HID_LCTRL, true, true, ShortcutPrefix::CtrlLeftAlt, true);
        st.handle_key(HID_LALT, true, true, ShortcutPrefix::CtrlLeftAlt, true);
        assert_eq!(
            st.handle_key(HID_M, true, true, ShortcutPrefix::CtrlLeftAlt, true),
            KeyOutcome { release_remote: true, action: KeyAction::Swallow(Some(HOTKEY_RELATIVE_MOUSE)) }
        );
        assert_eq!(
            st.handle_key(HID_M, false, true, ShortcutPrefix::CtrlLeftAlt, true),
            KeyOutcome { release_remote: false, action: KeyAction::Swallow(None) }
        );
    }

    #[test]
    fn monitor_helpers_cover_single_dual_primary_fallback_and_slots() {
        assert_eq!(effective_monitor_index(&[], -1), None);
        assert_eq!(next_monitor_index(&[], -1), None);
        assert_eq!(nth_monitor_index(&[], 1), None);

        let one = [mon(0, true)];
        assert_eq!(effective_monitor_index(&one, -1), Some(0));
        assert_eq!(effective_monitor_index(&one, 9), Some(0));
        assert_eq!(next_monitor_index(&one, 0), None);
        assert_eq!(nth_monitor_index(&one, 1), Some(0));
        assert_eq!(nth_monitor_index(&one, 2), None);

        // 列表顺序与索引值不同（热插拔/非连续索引）时按列表顺序循环
        let multi = [mon(2, false), mon(0, true), mon(5, false)];
        assert_eq!(effective_monitor_index(&multi, -1), Some(0));
        assert_eq!(next_monitor_index(&multi, -1), Some(5));
        assert_eq!(next_monitor_index(&multi, 5), Some(2));
        assert_eq!(next_monitor_index(&multi, 2), Some(0));
        assert_eq!(nth_monitor_index(&multi, 1), Some(2));
        assert_eq!(nth_monitor_index(&multi, 3), Some(5));
        assert_eq!(nth_monitor_index(&multi, 4), None);
    }
}

#[cfg(test)]
mod multi_session_tests;
