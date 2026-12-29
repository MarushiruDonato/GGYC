//! Windows 键鼠注入：把控制端发来的事件用 `SendInput` 注入到当前桌面。
//!
//! - 鼠标位置是视频画面内的归一化坐标，先去掉黑边换算到被串流的显示器，再换成虚拟桌面的绝对坐标。
//! - 键盘按扫描码注入（`KEYEVENTF_SCANCODE`），对应物理按键，不受主机键盘布局影响。
//! - 手机输入法提交的字符用 `KEYEVENTF_UNICODE` 输入到当前焦点，不读写剪贴板。
//! - `SendInput` 受 UIPI 限制：主机程序不是管理员时，无法操作以管理员身份运行的窗口。
//! - 注入都在一个专用线程上做：调用方（会话的输入任务）跑在 Tokio 线程池里，每个事件可能落在不同的工作线程上；
//!   而跟随输入桌面要 `SetThreadDesktop` 切换线程所在的桌面，不能拿池里的线程去切（见 [`crate::desktop`]）。

use std::{
    collections::HashSet,
    mem::size_of,
    sync::{Arc, Mutex, Condvar, atomic::{AtomicU64, Ordering}},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use stream_host::{InputInjector, InputTarget};
use stream_proto::{InputEvent, MouseButton, input::hid_to_win_scancode};
use windows_sys::Win32::UI::{
    Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
        MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VK_PAUSE,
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
const HID_NUM_LOCK: u16 = 0x53;
const HID_PAUSE: u16 = 0x48;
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
pub(crate) fn video_to_monitor_px(x: u16, y: u16, video: (u16, u16), mon: Rect) -> (i32, i32) {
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
pub(crate) fn px_to_absolute(px: i32, origin: i32, extent: i32) -> i32 {
    let extent = f64::from(extent.max(1));
    (((f64::from(px - origin) + 0.5) * 65536.0 / extent) as i32).clamp(0, 65535)
}

/// 投递给注入线程的命令。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Command {
    Inject(InputEvent, InputTarget),
    ReleaseAll,
}

/// 对齐主控端一次可提交的最大输入事件数。
const MAX_PENDING: usize = 1024;

#[derive(Default)]
struct Commands {
    pending: std::collections::VecDeque<Command>,
    stopped: bool,
}

#[derive(Clone, Default)]
struct WorkerQueue(Arc<(Mutex<Commands>, Condvar)>);

impl WorkerQueue {
    fn send(&self, cmd: Command) {
        if matches!(cmd, Command::Inject(InputEvent::MouseMoveRel { dx: 0, dy: 0 }, _)) {
            return;
        }
        let (state, wake) = &*self.0;
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stopped { return; }
        let pending = &mut state.pending;
        if let Command::Inject(InputEvent::MouseMoveRel { dx, dy }, _) = cmd
            && let Some(Command::Inject(InputEvent::MouseMoveRel { dx: ldx, dy: ldy }, _)) = pending.back_mut()
        {
            *ldx = ldx.saturating_add(dx);
            *ldy = ldy.saturating_add(dy);
            // 来回抵消了就不用再发
            if (*ldx, *ldy) == (0, 0) {
                pending.pop_back();
            }
            return;
        }
        if matches!(cmd, Command::Inject(InputEvent::MouseMove { .. }, _))
            && let Some(last @ Command::Inject(InputEvent::MouseMove { .. }, _)) = pending.back_mut()
        {
            *last = cmd;
            return;
        }
        if pending.len() >= MAX_PENDING {
            // Never discard the only key-up or button-up in a saturated queue.
            pending.clear();
            pending.push_back(Command::ReleaseAll);
        }
        pending.push_back(cmd);
        wake.notify_one();
    }

    fn stop(&self) {
        let (state, wake) = &*self.0;
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        state.stopped = true;
        state.pending.clear();
        wake.notify_one();
    }

    fn recv(&self) -> Option<Command> {
        let (state, wake) = &*self.0;
        let state = state.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = wake.wait_while(state, |s| !s.stopped && s.pending.is_empty())
            .unwrap_or_else(|e| e.into_inner());
        state.pending.pop_front()
    }
}

fn spawn_worker(
    name: &str,
    mut handle: impl FnMut(Command) + Send + 'static,
) -> std::io::Result<(WorkerQueue, JoinHandle<()>)> {
    let tx = WorkerQueue::default();
    let rx = tx.clone();
    let thread = std::thread::Builder::new().name(name.into()).spawn(move || {
        while let Some(cmd) = rx.recv() { handle(cmd); }
        handle(Command::ReleaseAll);
    })?;
    Ok((tx, thread))
}

pub struct WinInputInjector {
    tx: WorkerQueue,
    thread: Option<JoinHandle<()>>,
}

impl Default for WinInputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl WinInputInjector {
    pub fn new() -> Self {
        let mut injector = Injector::new();
        match spawn_worker("ggyc-input-inject", move |cmd| injector.run(cmd)) {
            Ok((tx, thread)) => Self { tx, thread: Some(thread) },
            Err(err) => {
                diag::warn!("input: cannot start injection thread, remote input is ignored: {err}");
                Self { tx: WorkerQueue::default(), thread: None }
            }
        }
    }
}

impl InputInjector for WinInputInjector {
    fn supports_unicode_input(&self) -> bool {
        true
    }

    fn supports_relative_mouse(&self) -> bool {
        true
    }

    fn inject(&mut self, event: InputEvent, target: InputTarget) {
        self.tx.send(Command::Inject(event, target));
    }

    /// 抬起所有按着的键。投递到注入线程（排在之前的事件后面）。
    fn release_all(&mut self) {
        self.tx.send(Command::ReleaseAll);
    }
}

/// 丢掉注入器时停掉注入线程：排着的事件丢弃，退出前抬起所有键。在 Tokio 里放到阻塞线程上等它退出。
impl Drop for WinInputInjector {
    fn drop(&mut self) {
        self.tx.stop();
        if let Some(worker) = self.thread.take() {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn_blocking(move || { let _ = worker.join(); });
            } else {
                let _ = worker.join();
            }
        }
    }
}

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
        if down && hid == HID_L && !self.pressed.contains(&HID_L)
            && !self.pressed.iter().any(|h| matches!(*h, 0xe0..=0xe2 | 0xe4..=0xe6)) {
            let wins: Vec<u16> =
                [HID_LEFT_GUI, HID_RIGHT_GUI].into_iter().filter(|k| self.pressed.contains(k)).collect();
            if !wins.is_empty() {
                let mut actions = vec![KeyAction::Mask];
                for win in wins {
                    self.pressed.remove(&win);
                    self.swallowed.insert(win);
                    actions.push(KeyAction::Send(win, false));
                }
                for other in self.pressed.drain() {
                    self.swallowed.insert(other);
                    actions.push(KeyAction::Send(other, false));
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

/// 一个字符需要一到两个 UTF-16 码元。将成对的按下和抬起交给同一次 SendInput，
/// 避免补充平面的字符被其他按键或桌面切换拆开。
fn unicode_inputs(c: char, out: &mut [INPUT; 4]) -> &[INPUT] {
    let mut units = [0u16; 2];
    let encoded = c.encode_utf16(&mut units);
    for (pair, unit) in out.as_chunks_mut::<2>().0.iter_mut().zip(encoded.iter()) {
        for (event, flags) in pair.iter_mut().zip([KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP]) {
            *event = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT { wVk: 0, wScan: *unit, dwFlags: flags, time: 0, dwExtraInfo: 0 },
                },
            };
        }
    }
    &out[..encoded.len() * 2]
}

fn mouse_input(dx: i32, dy: i32, data: i32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

fn move_input(x: i32, y: i32) -> INPUT {
    mouse_input(x, y, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)
}

/// 最近一次移动光标的注入器。几台设备同时控制时各有一个注入器，但系统只有一个光标，点击事件又不带坐标：
/// 光标被别人移走后，点击前要先移回自己的位置，否则会点在别人指着的地方。
static CURSOR_OWNER: Mutex<u64> = Mutex::new(0);

/// 最近一次注入鼠标事件的时刻，所有控制端共用。
static LAST_REMOTE_MOUSE: Mutex<Option<Instant>> = Mutex::new(None);

/// 距离最近一次注入鼠标事件多久，没注入过返回 None。光标监视线程用它分清光标是谁在动。
pub(crate) fn since_remote_mouse() -> Option<Duration> {
    LAST_REMOTE_MOUSE.lock().unwrap_or_else(|e| e.into_inner()).map(|t| t.elapsed())
}

/// 要在注入之前记：光标一动监视线程就可能读到，那时必须已经查得到这次注入。
fn note_remote_mouse() {
    *LAST_REMOTE_MOUSE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
}

/// 点击或滚动前要不要先把光标移回 `cursor`。
fn take_cursor(owner: &mut u64, id: u64, cursor: Option<(i32, i32)>) -> Option<(i32, i32)> {
    let cursor = cursor?;
    (std::mem::replace(owner, id) != id).then_some(cursor)
}

/// 注入线程上的状态：记着按下的键，缓存显示器矩形。
struct Injector {
    id: u64,
    /// 这个控制端最后把光标移到哪里（`SendInput` 的绝对坐标）
    cursor: Option<(i32, i32)>,
    keys: KeyState,
    pressed_buttons: HashSet<MouseButton>,
    monitors: Vec<Rect>,
    monitors_at: Option<Instant>,
}

impl Injector {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            cursor: None,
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
        self.send_inputs(std::slice::from_ref(input));
    }

    fn send_inputs(&self, inputs: &[INPUT]) {
        crate::desktop::follow_input_desktop(false);
        let send = || unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
        if send() == 0 && crate::desktop::follow_input_desktop(true) {
            send();
        }
    }

    fn move_cursor(&mut self, x: i32, y: i32) {
        let mut owner = CURSOR_OWNER.lock().unwrap_or_else(|e| e.into_inner());
        *owner = self.id;
        note_remote_mouse();
        self.cursor = Some((x, y));
        self.send(&move_input(x, y));
    }

    fn move_cursor_rel(&mut self, dx: i32, dy: i32) {
        let mut owner = CURSOR_OWNER.lock().unwrap_or_else(|e| e.into_inner());
        *owner = self.id;
        // Clear cached absolute cursor so subsequent clicks/wheels in relative mode
        // never inject a stray MOUSEEVENTF_ABSOLUTE move back to an old position.
        self.cursor = None;
        note_remote_mouse();
        self.send(&mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE));
    }

    /// 在这个控制端自己的光标位置上点击或滚动。
    fn send_at_cursor(&self, data: i32, flags: u32) {
        let mut owner = CURSOR_OWNER.lock().unwrap_or_else(|e| e.into_inner());
        let action = mouse_input(0, 0, data, flags);
        note_remote_mouse();
        match take_cursor(&mut owner, self.id, self.cursor) {
            Some((x, y)) => self.send_inputs(&[move_input(x, y), action]),
            None => self.send(&action),
        }
    }

    fn send_key(&self, hid: u16, down: bool) {
        let Some(ki) = key_input(hid, down) else {
            return;
        };
        self.send(&INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki } });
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
        self.send_at_cursor(data as i32, flags);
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
                self.move_cursor(px_to_absolute(px, vx, vw), px_to_absolute(py, vy, vh));
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                if dx != 0 || dy != 0 {
                    self.move_cursor_rel(i32::from(dx), i32::from(dy));
                }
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
                    self.send_at_cursor(i32::from(dy), MOUSEEVENTF_WHEEL);
                }
                if dx != 0 {
                    self.send_at_cursor(i32::from(dx), MOUSEEVENTF_HWHEEL);
                }
            }
            InputEvent::Key { hid, down } => {
                let actions = self.keys.key(hid, down);
                self.apply_keys(&actions);
            }
            InputEvent::Text(c) => self.send_inputs(unicode_inputs(c, &mut [INPUT::default(); 4])),
            InputEvent::ReleaseAll => self.release_all(),
        }
    }

    fn apply_keys(&mut self, actions: &[KeyAction]) {
        for action in actions {
            match *action {
                KeyAction::Send(hid, down) => self.send_key(hid, down),
                KeyAction::Mask => {
                    self.send_vk(VK_MASK, true);
                    self.send_vk(VK_MASK, false);
                }
                KeyAction::Lock => {
                    for button in std::mem::take(&mut self.pressed_buttons) {
                        self.send_button(button, false);
                    }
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


fn key_input(hid: u16, down: bool) -> Option<KEYBDINPUT> {
    let up = if down { 0 } else { KEYEVENTF_KEYUP };
    // Pause 是带 E1 前缀的序列，扫描码注入表达不了（只发 0x45 会变成 Num Lock），按虚拟键发
    if hid == HID_PAUSE {
        return Some(KEYBDINPUT { wVk: VK_PAUSE, wScan: 0, dwFlags: up, time: 0, dwExtraInfo: 0 });
    }
    let (scancode, extended) = injected_scancode(hid)?;
    let mut flags = KEYEVENTF_SCANCODE | up;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    Some(KEYBDINPUT { wVk: 0, wScan: scancode, dwFlags: flags, time: 0, dwExtraInfo: 0 })
}

/// 注入用的扫描码。按下 Num Lock 时系统报的是 0x45 带扩展标志，共用表照此记录；
/// 注入时带这个标志系统却不认，要去掉。
fn injected_scancode(hid: u16) -> Option<(u16, bool)> {
    match hid {
        HID_NUM_LOCK => Some((0x45, false)),
        _ => hid_to_win_scancode(hid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    const HID_A: u16 = 0x04;

    #[test]
    fn clicks_return_to_their_own_controllers_cursor() {
        let mut owner = 0;
        // 从没移动过光标的控制端没有自己的位置，在原处点
        assert_eq!(take_cursor(&mut owner, 1, None), None);
        owner = 1;
        assert_eq!(take_cursor(&mut owner, 1, Some((10, 20))), None);
        // 另一台把光标移走后，再点击时先移回来；接着点就不用再移
        owner = 2;
        assert_eq!(take_cursor(&mut owner, 1, Some((10, 20))), Some((10, 20)));
        assert_eq!(take_cursor(&mut owner, 1, Some((10, 20))), None);
        assert_eq!(take_cursor(&mut owner, 2, Some((3, 4))), Some((3, 4)));
    }

    #[test]
    fn unicode_typing_uses_one_pair_per_utf16_unit_without_virtual_keys() {
        for c in ['我', 'A', '！', '🦀', '𠀀'] {
            let mut events = [INPUT::default(); 4];
            let inputs = unicode_inputs(c, &mut events);
            let units: Vec<_> = c.to_string().encode_utf16().collect();
            assert_eq!(inputs.len(), units.len() * 2);
            for (pair, unit) in inputs.as_chunks::<2>().0.iter().zip(units) {
                for (input, up) in pair.iter().zip([0, KEYEVENTF_KEYUP]) {
                    assert_eq!(input.r#type, INPUT_KEYBOARD);
                    let key = unsafe { input.Anonymous.ki };
                    assert_eq!((key.wVk, key.wScan, key.dwFlags), (0, unit, KEYEVENTF_UNICODE | up));
                }
            }
        }
    }

    /// 只查系统的键盘表，不注入按键。
    #[test]
    fn num_lock_is_injected_as_a_key_the_system_knows() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VSC_TO_VK_EX, MapVirtualKeyW, VK_NUMLOCK};
        let key = |(scan, extended): (u16, bool)| unsafe {
            MapVirtualKeyW(u32::from(scan) | if extended { 0xE000 } else { 0 }, MAPVK_VSC_TO_VK_EX)
        };
        assert_eq!(key(injected_scancode(HID_NUM_LOCK).unwrap()), u32::from(VK_NUMLOCK));
        for hid in (0x04..=0x65).filter(|&hid| hid != 0x32) {
            if let Some(scan) = injected_scancode(hid) {
                assert_ne!(key(scan), 0, "HID {hid:#x}");
            }
        }
    }

    /// 只看要发的结构，不注入按键。
    #[test]
    fn pause_is_injected_by_virtual_key_not_as_num_lock() {
        for (down, up) in [(true, 0), (false, KEYEVENTF_KEYUP)] {
            let key = key_input(0x48, down).unwrap();
            assert_eq!((key.wVk, key.wScan, key.dwFlags), (VK_PAUSE, 0, up));
        }
        let num_lock = key_input(HID_NUM_LOCK, true).unwrap();
        assert_eq!((num_lock.wVk, num_lock.wScan, num_lock.dwFlags), (0, 0x45, KEYEVENTF_SCANCODE));
    }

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
    fn releases_all_held_keys_before_switching_desktops() {
        let mut k = KeyState::default();
        k.key(HID_A, true);
        k.key(HID_LEFT_GUI, true);
        k.key(HID_RIGHT_GUI, true);
        let actions = k.key(HID_L, true);
        assert_eq!(actions.first(), Some(&KeyAction::Mask));
        assert_eq!(actions.last(), Some(&KeyAction::Lock));
        assert!(actions.contains(&KeyAction::Send(HID_LEFT_GUI, false)));
        assert!(actions.contains(&KeyAction::Send(HID_RIGHT_GUI, false)));
        assert!(k.pressed.is_empty());
        assert!(actions.contains(&KeyAction::Send(HID_A, false)));
        assert!(k.key(HID_A, false).is_empty());
    }

    #[test]
    fn repeat_l_before_win_and_modified_chords_do_not_lock() {
        let mut k = KeyState::default();
        k.key(HID_L, true);
        k.key(HID_LEFT_GUI, true);
        assert_eq!(k.key(HID_L, true), [KeyAction::Send(HID_L, true)]);
        assert_eq!(k.key(HID_L, false), [KeyAction::Send(HID_L, false)]);
        for modifier in [0xe0, 0xe1, 0xe2, 0xe4, 0xe5, 0xe6] {
            let mut k = KeyState::default();
            k.key(modifier, true);
            k.key(HID_LEFT_GUI, true);
            assert_eq!(k.key(HID_L, true), [KeyAction::Send(HID_L, true)]);
        }
    }

    #[test]
    fn pending_input_is_bounded_coalesced_and_cancelled() {
        let target = InputTarget { monitor_index: 0, video_width: 1, video_height: 1 };
        let q = WorkerQueue::default();
        for x in 0..1000 { q.send(Command::Inject(InputEvent::MouseMove { x, y: 1 }, target)); }
        assert_eq!(q.0.0.lock().unwrap().pending.len(), 1);
        for _ in 0..=MAX_PENDING { q.send(Command::Inject(InputEvent::Key { hid: HID_A, down: true }, target)); }
        assert!(q.0.0.lock().unwrap().pending.len() <= MAX_PENDING);
        q.stop();
        assert_eq!(q.recv(), None);
    }

    #[test]
    fn worker_queue_coalesces_relative_moves_with_saturation() {
        let target = InputTarget { monitor_index: 0, video_width: 1, video_height: 1 };
        let q = WorkerQueue::default();
        q.send(Command::Inject(InputEvent::MouseMoveRel { dx: 0, dy: 0 }, target));
        assert!(q.0.0.lock().unwrap().pending.is_empty());
        q.send(Command::Inject(InputEvent::MouseMoveRel { dx: 3, dy: 0 }, target));
        q.send(Command::Inject(InputEvent::MouseMoveRel { dx: -3, dy: 0 }, target));
        assert!(q.0.0.lock().unwrap().pending.is_empty());
        q.send(Command::Inject(InputEvent::MouseMoveRel { dx: 12, dy: -7 }, target));
        q.send(Command::Inject(InputEvent::MouseMoveRel { dx: -5, dy: 10 }, target));
        q.send(Command::Inject(InputEvent::Key { hid: HID_A, down: true }, target));
        q.send(Command::Inject(InputEvent::MouseMoveRel { dx: i16::MAX, dy: i16::MIN }, target));
        q.send(Command::Inject(InputEvent::MouseMoveRel { dx: 50, dy: -50 }, target));
        assert_eq!(
            q.recv(),
            Some(Command::Inject(InputEvent::MouseMoveRel { dx: 7, dy: 3 }, target))
        );
        assert_eq!(
            q.recv(),
            Some(Command::Inject(InputEvent::Key { hid: HID_A, down: true }, target))
        );
        assert_eq!(
            q.recv(),
            Some(Command::Inject(InputEvent::MouseMoveRel { dx: i16::MAX, dy: i16::MIN }, target))
        );
        q.stop();
        assert_eq!(q.recv(), None);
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
        assert!(k.release_all().is_empty());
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
            std::thread::spawn(move || tx.send(cmd)).join().unwrap();
        }
        // 丢掉发送端后线程处理完排着的命令再退出
        let deadline = Instant::now() + Duration::from_secs(2);
        while seen.lock().unwrap().len() < cmds.len() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        tx.stop();
        thread.join().unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[..cmds.len()].iter().map(|(_, c)| *c).collect::<Vec<_>>(), cmds);
        assert_eq!(seen.last().unwrap().1, Command::ReleaseAll);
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
