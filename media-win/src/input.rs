//! Windows 键鼠注入：把控制端发来的事件用 `SendInput` 注入到当前桌面。
//!
//! - 鼠标位置是视频画面内的归一化坐标，先去掉黑边换算到被串流的显示器，再换成虚拟桌面的绝对坐标。
//! - 键盘按扫描码注入（`KEYEVENTF_SCANCODE`），对应物理按键，不受主机键盘布局影响。
//! - `SendInput` 受 UIPI 限制：主机程序不是管理员时，无法操作以管理员身份运行的窗口。
//! - 注入都在一个专用线程上做：调用方（会话的输入任务）跑在 Tokio 线程池里，每个事件可能落在不同的工作线程上；
//!   而跟随输入桌面要 `SetThreadDesktop` 切换线程所在的桌面，不能拿池里的线程去切（见 [`crate::desktop`]）。

use std::{
    collections::HashSet,
    mem::size_of,
    sync::mpsc,
    thread::JoinHandle,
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

/// 投递给注入线程的命令。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Command {
    Inject(InputEvent, InputTarget),
    ReleaseAll,
}

/// 起一个专用线程按顺序处理命令；发送端全部丢掉后，处理完已投递的命令就退出。
fn spawn_worker(
    name: &str,
    mut handle: impl FnMut(Command) + Send + 'static,
) -> std::io::Result<(mpsc::Sender<Command>, JoinHandle<()>)> {
    let (tx, rx) = mpsc::channel::<Command>();
    let thread = std::thread::Builder::new().name(name.into()).spawn(move || {
        while let Ok(cmd) = rx.recv() {
            handle(cmd);
        }
    })?;
    Ok((tx, thread))
}

/// 键鼠注入器。对外接口和以前一样（[`InputInjector`]），事件经通道交给专用的注入线程执行：
/// 只有那个线程会切换桌面（锁屏、UAC 确认框时切到安全桌面），线程退出时切回原桌面并关掉句柄。
pub struct WinInputInjector {
    backend: Backend,
}

enum Backend {
    Thread { tx: Option<mpsc::Sender<Command>>, thread: Option<JoinHandle<()>> },
    /// 注入线程起不来时退回到在调用线程上直接注入（不跟随输入桌面）
    Inline(Injector),
}

impl Default for WinInputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl WinInputInjector {
    pub fn new() -> Self {
        let mut injector = Injector::new(true);
        match spawn_worker("ggyc-input-inject", move |cmd| injector.run(cmd)) {
            Ok((tx, thread)) => Self { backend: Backend::Thread { tx: Some(tx), thread: Some(thread) } },
            Err(err) => {
                diag::warn!("input: cannot start injection thread, injecting inline: {err}");
                Self { backend: Backend::Inline(Injector::new(false)) }
            }
        }
    }

    fn submit(&mut self, cmd: Command) {
        match &mut self.backend {
            Backend::Thread { tx, .. } => {
                // 注入线程只会在发送端丢掉后退出，这里发失败说明它 panic 了：没法再注入，丢掉即可
                if let Some(tx) = tx {
                    let _ = tx.send(cmd);
                }
            }
            Backend::Inline(injector) => injector.run(cmd),
        }
    }
}

impl InputInjector for WinInputInjector {
    fn inject(&mut self, event: InputEvent, target: InputTarget) {
        self.submit(Command::Inject(event, target));
    }

    /// 抬起所有按着的键。投递到注入线程（排在之前的事件后面）；
    /// 注入器随后被丢掉时，线程会先处理完它再退出。
    fn release_all(&mut self) {
        self.submit(Command::ReleaseAll);
    }
}

/// 丢掉注入器时最多等注入线程这么久，让排着的事件（通常是最后的“抬起所有键”）注入完。
const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

impl Drop for WinInputInjector {
    fn drop(&mut self) {
        if let Backend::Thread { tx, thread } = &mut self.backend {
            // 关掉发送端：线程处理完排着的命令就退出（退出时切回原桌面、关掉桌面句柄）
            drop(tx.take());
            if let Some(thread) = thread.take() {
                // 调用方在 Tokio 线程上，不无限等：注入卡住时让线程自己收尾
                let deadline = Instant::now() + DRAIN_TIMEOUT;
                while !thread.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                if thread.is_finished() {
                    let _ = thread.join();
                } else {
                    diag::warn!("input: injection thread still busy after {} ms, detaching", DRAIN_TIMEOUT.as_millis());
                }
            }
        }
    }
}

/// 键盘事件处理后要做的事。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAction {
    /// 注入一个按键（HID 键码）
    Send(u16, bool),
    /// 按一下没有用途的键，免得之后单独抬起 Win 键时弹出开始菜单
    Mask,
    /// 锁屏（Win+L）
    Lock,
}

/// 键盘状态：记着已经注入的按下键，并处理 Win+L。不碰系统接口，方便测试。
///
/// Win+L 是系统保留的组合键，注入的按键锁不了屏，只能直接调锁屏。顺序很要紧：
/// 必须先在当前桌面上发掩码键、抬起已注入的 Win 键，最后再锁屏。锁屏一调桌面就切到登录界面，
/// 之后再发的键都落到登录界面上：掩码键挡不住开始菜单，Win 键也会一直按在原桌面里。
/// 这次组合里的 L 和 Win 之后的连发（按住不放）和抬起全部吞掉：不然连发会重复锁屏，
/// 或者在 Win 已经抬起后变成普通的“l”打进登录界面的密码框。
#[derive(Debug, Default)]
struct KeyState {
    /// 已注入、还没抬起的键
    pressed: HashSet<u16>,
    /// 吞掉的键：直到控制端发来它的抬起之前，它的按下（连发）和抬起都不注入
    swallowed: HashSet<u16>,
}

impl KeyState {
    fn key(&mut self, hid: u16, down: bool) -> Vec<KeyAction> {
        if self.swallowed.contains(&hid) {
            if !down {
                self.swallowed.remove(&hid);
            }
            return Vec::new();
        }
        if down && hid == HID_L {
            let wins: Vec<u16> =
                [HID_LEFT_GUI, HID_RIGHT_GUI].into_iter().filter(|k| self.pressed.contains(k)).collect();
            if !wins.is_empty() {
                let mut actions = vec![KeyAction::Mask];
                for win in wins {
                    self.pressed.remove(&win);
                    self.swallowed.insert(win);
                    actions.push(KeyAction::Send(win, false));
                }
                self.swallowed.insert(HID_L);
                actions.push(KeyAction::Lock);
                return actions;
            }
        }
        if down {
            // 重复的按下照发：这就是按住不放时的连发
            self.pressed.insert(hid);
            vec![KeyAction::Send(hid, true)]
        } else if self.pressed.remove(&hid) {
            vec![KeyAction::Send(hid, false)]
        } else {
            // 没按下过的键不发抬起（控制端可能重复发抬起）
            Vec::new()
        }
    }

    /// 抬起所有已注入的键，忘掉吞掉的键。
    fn release_all(&mut self) -> Vec<KeyAction> {
        self.swallowed.clear();
        std::mem::take(&mut self.pressed).into_iter().map(|hid| KeyAction::Send(hid, false)).collect()
    }
}

/// 注入线程上的状态：记着按下的键，缓存显示器矩形。
struct Injector {
    /// 是否跟随输入桌面（只在专用注入线程上为真）
    follow_desktop: bool,
    keys: KeyState,
    pressed_buttons: HashSet<MouseButton>,
    monitors: Vec<Rect>,
    monitors_at: Option<Instant>,
}

impl Injector {
    fn new(follow_desktop: bool) -> Self {
        Self {
            follow_desktop,
            keys: KeyState::default(),
            pressed_buttons: HashSet::new(),
            monitors: Vec::new(),
            monitors_at: None,
        }
    }

    fn run(&mut self, cmd: Command) {
        match cmd {
            Command::Inject(event, target) => self.inject(event, target),
            Command::ReleaseAll => self.release_all(),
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
    fn send(&self, input: &INPUT) {
        if !self.follow_desktop {
            unsafe { SendInput(1, input, size_of::<INPUT>() as i32) };
            return;
        }
        crate::desktop::follow_input_desktop(false);
        if unsafe { SendInput(1, input, size_of::<INPUT>() as i32) } == 0 && crate::desktop::follow_input_desktop(true) {
            unsafe { SendInput(1, input, size_of::<INPUT>() as i32) };
        }
    }

    fn send_mouse(&self, dx: i32, dy: i32, data: i32, flags: u32) {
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
        self.send(&input);
    }

    fn send_key(&self, hid: u16, down: bool) {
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
        self.send(&input);
    }

    fn send_vk(&self, vk: u16, down: bool) {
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
        self.send(&input);
    }

    fn send_button(&self, button: MouseButton, down: bool) {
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
        self.send_mouse(0, 0, data as i32, flags);
    }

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
                self.send_mouse(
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
                    self.send_button(button, down);
                }
            }
            InputEvent::Wheel { dx, dy } => {
                if dy != 0 {
                    self.send_mouse(0, 0, i32::from(dy), MOUSEEVENTF_WHEEL);
                }
                if dx != 0 {
                    self.send_mouse(0, 0, i32::from(dx), MOUSEEVENTF_HWHEEL);
                }
            }
            InputEvent::Key { hid, down } => {
                let actions = self.keys.key(hid, down);
                self.apply_keys(&actions);
            }
            InputEvent::ReleaseAll => self.release_all(),
        }
    }

    fn apply_keys(&self, actions: &[KeyAction]) {
        for action in actions {
            match *action {
                KeyAction::Send(hid, down) => self.send_key(hid, down),
                KeyAction::Mask => {
                    self.send_vk(VK_MASK, true);
                    self.send_vk(VK_MASK, false);
                }
                KeyAction::Lock => {
                    if unsafe { LockWorkStation() } != 0 {
                        diag::log!("input: Win+L, locked the workstation");
                    } else {
                        diag::warn!("input: Win+L, LockWorkStation failed: {}", std::io::Error::last_os_error());
                    }
                }
            }
        }
    }

    fn release_all(&mut self) {
        let actions = self.keys.release_all();
        self.apply_keys(&actions);
        for button in std::mem::take(&mut self.pressed_buttons) {
            self.send_button(button, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const HID_A: u16 = 0x04;

    #[test]
    fn win_l_masks_and_releases_win_before_locking() {
        let mut k = KeyState::default();
        assert_eq!(k.key(HID_LEFT_GUI, true), [KeyAction::Send(HID_LEFT_GUI, true)]);
        assert_eq!(
            k.key(HID_L, true),
            [KeyAction::Mask, KeyAction::Send(HID_LEFT_GUI, false), KeyAction::Lock],
            "掩码键和 Win 抬起都要在锁屏之前"
        );
        assert!(k.pressed.is_empty(), "Win 不能残留在已按下的键里");
    }

    #[test]
    fn holding_win_l_locks_once_and_types_nothing() {
        let mut k = KeyState::default();
        k.key(HID_RIGHT_GUI, true);
        assert!(k.key(HID_L, true).contains(&KeyAction::Lock));
        // 按住不放：L 连发、Win 连发都吞掉，不再锁屏，也不打出“l”
        for _ in 0..5 {
            assert!(k.key(HID_L, true).is_empty());
        }
        assert!(k.key(HID_RIGHT_GUI, true).is_empty());
        assert!(k.key(HID_L, false).is_empty());
        assert!(k.key(HID_RIGHT_GUI, false).is_empty());
        // 都松开后一切照常
        assert_eq!(k.key(HID_L, true), [KeyAction::Send(HID_L, true)]);
        assert_eq!(k.key(HID_L, false), [KeyAction::Send(HID_L, false)]);
        assert!(k.pressed.is_empty() && k.swallowed.is_empty());
    }

    #[test]
    fn both_win_keys_are_released_and_other_keys_untouched() {
        let mut k = KeyState::default();
        k.key(HID_A, true);
        k.key(HID_LEFT_GUI, true);
        k.key(HID_RIGHT_GUI, true);
        let actions = k.key(HID_L, true);
        assert_eq!(actions.first(), Some(&KeyAction::Mask));
        assert_eq!(actions.last(), Some(&KeyAction::Lock));
        assert!(actions.contains(&KeyAction::Send(HID_LEFT_GUI, false)));
        assert!(actions.contains(&KeyAction::Send(HID_RIGHT_GUI, false)));
        assert_eq!(k.pressed, HashSet::from([HID_A]));
        assert_eq!(k.key(HID_A, false), [KeyAction::Send(HID_A, false)]);
    }

    #[test]
    fn plain_keys_repeat_and_ignore_stray_key_ups() {
        let mut k = KeyState::default();
        assert_eq!(k.key(HID_L, true), [KeyAction::Send(HID_L, true)]);
        assert_eq!(k.key(HID_L, true), [KeyAction::Send(HID_L, true)]);
        assert_eq!(k.key(HID_L, false), [KeyAction::Send(HID_L, false)]);
        assert!(k.key(HID_L, false).is_empty());
    }

    #[test]
    fn release_all_clears_swallowed_keys() {
        let mut k = KeyState::default();
        k.key(HID_A, true);
        k.key(HID_LEFT_GUI, true);
        k.key(HID_L, true);
        assert_eq!(k.release_all(), [KeyAction::Send(HID_A, false)]);
        // 会话重来后控制端不会补发旧的抬起：L 必须能直接按
        assert_eq!(k.key(HID_L, true), [KeyAction::Send(HID_L, true)]);
    }

    #[test]
    fn worker_runs_commands_in_order_on_one_dedicated_thread() {
        let seen: Arc<Mutex<Vec<(std::thread::ThreadId, Command)>>> = Arc::default();
        let log = seen.clone();
        let (tx, thread) =
            spawn_worker("test-inject", move |cmd| log.lock().unwrap().push((std::thread::current().id(), cmd))).unwrap();
        let target = InputTarget { monitor_index: 0, video_width: 1920, video_height: 1080 };
        let cmds = [
            Command::Inject(InputEvent::Key { hid: 4, down: true }, target),
            Command::Inject(InputEvent::MouseMove { x: 1, y: 2 }, target),
            Command::ReleaseAll,
        ];
        // 从多个线程依次投递（模拟 Tokio 任务在不同工作线程间迁移）
        for cmd in cmds {
            let tx = tx.clone();
            std::thread::spawn(move || tx.send(cmd).unwrap()).join().unwrap();
        }
        // 丢掉发送端后线程处理完排着的命令再退出
        drop(tx);
        thread.join().unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.iter().map(|(_, c)| *c).collect::<Vec<_>>(), cmds);
        let worker = seen[0].0;
        assert_ne!(worker, std::thread::current().id());
        assert!(seen.iter().all(|(id, _)| *id == worker));
    }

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
