//! Windows 键鼠注入：把控制端发来的事件用 `SendInput` 注入到当前桌面。
//!
//! - 鼠标位置是视频画面内的归一化坐标，先去掉黑边换算到被串流的显示器，再换成虚拟桌面的绝对坐标。
//! - 键盘按扫描码注入（`KEYEVENTF_SCANCODE`），对应物理按键，不受主机键盘布局影响。
//! - `SendInput` 受 UIPI 限制：主机程序不是管理员时，无法操作以管理员身份运行的窗口。

use std::{
    collections::HashSet,
    mem::size_of,
    time::{Duration, Instant},
};

use stream_host::{InputInjector, InputTarget};
use stream_proto::{InputEvent, MouseButton, input::hid_to_win_scancode};
use windows_sys::Win32::UI::{
    Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
        MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
    },
    WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    },
};

use windows_sys::Win32::System::Shutdown::LockWorkStation;

use crate::displays::monitor_rects;

/// USB HID 键码：L、左右 Win 键
const HID_L: u16 = 0x0F;
const HID_LEFT_GUI: u16 = 0xE3;
const HID_RIGHT_GUI: u16 = 0xE7;
/// 没有分配用途的虚拟键（0xE8），用来打断“单独按了一下 Win 键”
const VK_MASK: u16 = 0xE8;

/// 主机进程是否以管理员身份运行。
///
/// 不是管理员时，`SendInput` 注入的键鼠对管理员窗口无效，以管理员权限运行的软件
/// （例如某些输入法的语音输入热键）也会忽略这些按键。
pub fn is_elevated() -> bool {
    unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
}

/// 显示器矩形的缓存时间：每个鼠标事件都重新枚举显示器没有必要。
const MONITOR_CACHE_TTL: Duration = Duration::from_millis(500);
const XBUTTON1: u32 = 1;
const XBUTTON2: u32 = 2;

type Rect = (i32, i32, i32, i32);

/// 视频画面内的归一化坐标 → 显示器上的像素坐标（虚拟桌面坐标系）。
///
/// 显示器按比例缩放后居中放进视频帧（比例不一致时带黑边），所以要先减掉黑边；
/// 落在黑边上的位置收到最近的屏幕边缘。
pub fn video_to_monitor_px(x: u16, y: u16, video: (u16, u16), mon: Rect) -> (i32, i32) {
    let (left, top, right, bottom) = mon;
    let mw = f64::from((right - left).max(1));
    let mh = f64::from((bottom - top).max(1));
    let (vw, vh) = (f64::from(video.0.max(1)), f64::from(video.1.max(1)));
    let scale = (vw / mw).min(vh / mh);
    let (cw, ch) = (mw * scale, mh * scale);
    let (ox, oy) = ((vw - cw) / 2.0, (vh - ch) / 2.0);
    let fx = ((f64::from(x) / 65535.0 * vw - ox) / cw).clamp(0.0, 1.0);
    let fy = ((f64::from(y) / 65535.0 * vh - oy) / ch).clamp(0.0, 1.0);
    (
        left + (fx * (mw - 1.0)).round() as i32,
        top + (fy * (mh - 1.0)).round() as i32,
    )
}

/// 虚拟桌面像素坐标 → `SendInput` 的绝对坐标（0..=65535，取像素中心，系统换算回来不会偏一个像素）。
pub fn px_to_absolute(px: i32, origin: i32, extent: i32) -> i32 {
    let extent = f64::from(extent.max(1));
    (((f64::from(px - origin) + 0.5) * 65536.0 / extent) as i32).clamp(0, 65535)
}

pub struct WinInputInjector {
    pressed_keys: HashSet<u16>,
    pressed_buttons: HashSet<MouseButton>,
    monitors: Vec<Rect>,
    monitors_at: Option<Instant>,
}

impl Default for WinInputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl WinInputInjector {
    pub fn new() -> Self {
        Self {
            pressed_keys: HashSet::new(),
            pressed_buttons: HashSet::new(),
            monitors: Vec::new(),
            monitors_at: None,
        }
    }

    fn monitor_rect(&mut self, index: i32) -> Option<Rect> {
        if self.monitors_at.is_none_or(|t| t.elapsed() >= MONITOR_CACHE_TTL) {
            self.monitors = monitor_rects();
            self.monitors_at = Some(Instant::now());
        }
        // 序号 -1 是系统主屏，枚举结果里主屏排在第 0 个
        let idx = usize::try_from(index).unwrap_or(0);
        self.monitors.get(idx).or_else(|| self.monitors.first()).copied()
    }

    /// 发出一个输入事件。注入线程先跟到当前输入桌面（锁屏、UAC 确认框时是安全桌面），
    /// 发失败（桌面刚切换）就强制重查一次桌面再发。
    fn send(input: &INPUT) {
        crate::desktop::follow_input_desktop(false);
        if unsafe { SendInput(1, input, size_of::<INPUT>() as i32) } == 0 && crate::desktop::follow_input_desktop(true) {
            unsafe { SendInput(1, input, size_of::<INPUT>() as i32) };
        }
    }

    fn send_mouse(dx: i32, dy: i32, data: i32, flags: u32) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send(&input);
    }

    fn send_key(hid: u16, down: bool) {
        let Some((scancode, extended)) = hid_to_win_scancode(hid) else {
            return;
        };
        let mut flags = KEYEVENTF_SCANCODE;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0,
                    wScan: scancode,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send(&input);
    }

    fn send_vk(vk: u16, down: bool) {
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if down { 0 } else { KEYEVENTF_KEYUP },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send(&input);
    }

    fn send_button(button: MouseButton, down: bool) {
        let (flags, data) = match (button, down) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
            (MouseButton::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1),
            (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
            (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2),
        };
        Self::send_mouse(0, 0, data as i32, flags);
    }
}

impl InputInjector for WinInputInjector {
    fn inject(&mut self, event: InputEvent, target: InputTarget) {
        match event {
            InputEvent::MouseMove { x, y } => {
                let Some(mon) = self.monitor_rect(target.monitor_index) else {
                    return;
                };
                let (px, py) =
                    video_to_monitor_px(x, y, (target.video_width, target.video_height), mon);
                let (vx, vy, vw, vh) = unsafe {
                    (
                        GetSystemMetrics(SM_XVIRTUALSCREEN),
                        GetSystemMetrics(SM_YVIRTUALSCREEN),
                        GetSystemMetrics(SM_CXVIRTUALSCREEN),
                        GetSystemMetrics(SM_CYVIRTUALSCREEN),
                    )
                };
                Self::send_mouse(
                    px_to_absolute(px, vx, vw),
                    px_to_absolute(py, vy, vh),
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                );
            }
            InputEvent::MouseButton { button, down } => {
                // 没按下过的键不发抬起（控制端可能重复发抬起）
                let changed = if down {
                    self.pressed_buttons.insert(button)
                } else {
                    self.pressed_buttons.remove(&button)
                };
                if changed {
                    Self::send_button(button, down);
                }
            }
            InputEvent::Wheel { dx, dy } => {
                if dy != 0 {
                    Self::send_mouse(0, 0, i32::from(dy), MOUSEEVENTF_WHEEL);
                }
                if dx != 0 {
                    Self::send_mouse(0, 0, i32::from(dx), MOUSEEVENTF_HWHEEL);
                }
            }
            InputEvent::Key { hid, down } => {
                // Win+L 是系统保留的组合键，注入的按键锁不了屏：直接调锁屏
                if down
                    && hid == HID_L
                    && (self.pressed_keys.contains(&HID_LEFT_GUI) || self.pressed_keys.contains(&HID_RIGHT_GUI))
                    && unsafe { LockWorkStation() } != 0
                {
                    diag::log!("input: Win+L, locked the workstation");
                    // 插一个没有用途的按键，免得之后单独抬起 Win 键时弹出开始菜单
                    Self::send_vk(VK_MASK, true);
                    Self::send_vk(VK_MASK, false);
                    return;
                }
                if down {
                    // 重复的按下照发：这就是按住不放时的连发
                    self.pressed_keys.insert(hid);
                    Self::send_key(hid, true);
                } else if self.pressed_keys.remove(&hid) {
                    Self::send_key(hid, false);
                }
            }
            InputEvent::ReleaseAll => self.release_all(),
        }
    }

    fn release_all(&mut self) {
        for hid in self.pressed_keys.drain() {
            Self::send_key(hid, false);
        }
        for button in self.pressed_buttons.drain() {
            Self::send_button(button, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_full_frame_to_monitor_corners() {
        // 16:9 显示器放进 16:9 视频：没有黑边，四角对四角
        let mon = (0, 0, 2560, 1440);
        assert_eq!(video_to_monitor_px(0, 0, (1920, 1080), mon), (0, 0));
        assert_eq!(video_to_monitor_px(65535, 65535, (1920, 1080), mon), (2559, 1439));
        assert_eq!(video_to_monitor_px(32768, 32768, (1920, 1080), mon), (1280, 720));
    }

    #[test]
    fn removes_letterbox_and_keeps_monitor_offset() {
        // 副屏 16:10（1920x1200，位于主屏左侧）放进 1920x1080：左右各 96 像素黑边
        let mon = (-1920, 0, 0, 1200);
        let video = (1920, 1080);
        // 左黑边内的位置收到屏幕左边缘
        assert_eq!(video_to_monitor_px(0, 0, video, mon), (-1920, 0));
        // 画面正中间 → 屏幕正中间
        let (cx, cy) = video_to_monitor_px(32768, 32768, video, mon);
        assert!((cx - (-960)).abs() <= 1 && (cy - 600).abs() <= 1, "{cx},{cy}");
        // 内容区左边缘（x = 96/1920）→ 屏幕最左一列；右边缘 → 最右一列
        let left_edge = (96.0 / 1920.0 * 65535.0f64).round() as u16;
        let right_edge = (1824.0 / 1920.0 * 65535.0f64).round() as u16;
        assert_eq!(video_to_monitor_px(left_edge, 65535, video, mon), (-1920, 1199));
        assert_eq!(video_to_monitor_px(right_edge, 65535, video, mon), (-1, 1199));
    }

    #[test]
    fn absolute_coords_round_trip_to_the_same_pixel() {
        // 系统按 px = abs * extent / 65536 换算回像素，必须落回原像素
        for (origin, extent) in [(0, 1920), (-1920, 4480), (0, 3840), (-2560, 5120)] {
            for px in [origin, origin + 1, origin + extent / 2, origin + extent - 1] {
                let abs = px_to_absolute(px, origin, extent);
                let back = origin + (i64::from(abs) * i64::from(extent) / 65536) as i32;
                assert_eq!(back, px, "origin={origin} extent={extent}");
            }
        }
    }
}
